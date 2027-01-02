//! Packs a web app's client bundle.
//!
//! One archive (the format of [`crate::bundle`]) holds the web runtime, the linked wasm module,
//! the eager UI fonts and the icons, in that order. Its Brotli and Gzip forms are each one
//! stream, flushed after each of the four groups, so the manifest can say at which compressed
//! byte the runtime, the module, the fonts and the icons are complete, and the page's progress
//! shows real boundaries.
//!
//! A bundle is committed to a folder through [`stage_bundle`]: every file is written under a
//! temporary name, and the commit moves them into place, the manifest last. A reader never sees
//! a half-built bundle, and a build that fails before its commit leaves the bundle from before
//! it whole.

use crate::bundle::{encode_mtwb, path_refusal, BundleManifest, BundlePartSummary, BundleSpec, WireArtifact, BUNDLE_CHUNK_BYTES, HOST_JS_PATH,
    KIND_ASSET, KIND_FONT, KIND_HOST_JS, KIND_WASM, PART_IDS};
use crate::builder::CLOSURE_FILE;
use makepad_network::digest::sha256_hash;
use std::{fs, io::{self, Write}, path::{Path, PathBuf}, sync::atomic::{AtomicU64, Ordering}};

/// The web runtime for a module on shared (`threaded`) or unshared memory.
pub fn host_runtime(root: &Path, threaded: bool) -> Result<String, String> {
    use makepad_web_pack::js::{peer_host_js, PEER_HOST_STRIPPED, PEER_HOST_THREADED_STRIPPED};
    if !threaded { return peer_host_js(root, PEER_HOST_STRIPPED) }
    // The static export reader removes whitespace. Delimit the audio worklet's
    // global before the word operator so the shipped code checks as written.
    let js = peer_host_js(root, PEER_HOST_THREADED_STRIPPED)?;
    Ok(js.replace("wasm.exports.__makepad_cannot_block instanceof", "(wasm.exports.__makepad_cannot_block) instanceof"))
}

/// The custom section of a linked app that lists its font files.
pub const FONT_ASSET_SECTION: &str = "makepad.font-assets.v1";
/// ID1 ID2, deflate, no flags, no time, no extra flags, unknown OS (RFC 1952).
const GZIP_HEADER: [u8; 10] = [0x1f, 0x8b, 0x08, 0, 0, 0, 0, 0, 0, 0xff];
const PART_LABELS: [&str; 4] = ["Web runtime", "WebAssembly engine", "UI fonts", "Icons & graphics"];
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackProfile {
    /// A build made while a browser waits: Brotli 7, Gzip 6.
    OnDemand,
    /// A release bundle: Brotli 9, Gzip 9.
    Production,
}

impl PackProfile {
    fn levels(self) -> (u32, u8) { match self { Self::OnDemand => (7, 6), Self::Production => (9, 9) } }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackPhase { Optimizing, Packing, Compressing }

/// Hears a pack: each phase as it begins, then how much of it is done.
pub trait PackProgress {
    fn phase(&mut self, phase: PackPhase);
    /// `done` of `total` units of the phase under way.
    fn step(&mut self, _done: u64, _total: u64) {}
}

/// A closure hears the phases alone.
impl<F: FnMut(PackPhase)> PackProgress for F {
    fn phase(&mut self, phase: PackPhase) { self(phase) }
}

/// Brotli takes about this many times as long as Gzip for each byte; a compression step's
/// share of the bar follows.
const BROTLI_COST: u64 = 3;
/// Brotli hears its input in pieces this large, so a large group moves the bar as it goes.
const BROTLI_PIECE: usize = 256 << 10;

/// What goes into a bundle. Font and asset paths are the dependency paths the client looks
/// its resources up by (`<crate>/resources/...`).
pub struct PackInput {
    pub host_js: Vec<u8>,
    pub wasm: Vec<u8>,
    pub fonts: Vec<(String, Vec<u8>)>,
    pub assets: Vec<(String, Vec<u8>)>,
    pub build_id: String,
}

pub struct PackedBundle {
    pub manifest: BundleManifest,
    pub archive: Vec<u8>,
    pub br: Vec<u8>,
    pub gz: Vec<u8>,
}

/// Archives and compresses `input`. A forbidden font, a path that is not normalized, or a
/// module that is not wasm is refused before anything is compressed.
pub fn pack_mtwb(spec: &BundleSpec, input: &PackInput, profile: PackProfile) -> Result<PackedBundle, String> {
    pack_mtwb_with(spec, input, profile, &mut |_: PackPhase| {})
}

/// [`pack_mtwb`], telling `progress` of the archive (packing) and of each compressed piece.
pub fn pack_mtwb_with(spec: &BundleSpec, input: &PackInput, profile: PackProfile, progress: &mut dyn PackProgress) -> Result<PackedBundle, String> {
    let mut entries: Vec<(u8, &str, &[u8])> = vec![(KIND_HOST_JS, HOST_JS_PATH, &input.host_js), (KIND_WASM, spec.wasm_path, &input.wasm)];
    entries.extend(input.fonts.iter().map(|(path, bytes)| (KIND_FONT, path.as_str(), bytes.as_slice())));
    entries.extend(input.assets.iter().map(|(path, bytes)| (KIND_ASSET, path.as_str(), bytes.as_slice())));
    for (kind, path, _) in &entries {
        if let Some(why) = path_refusal(spec, *kind, path) { return Err(format!("{path}: {why}")) }
    }
    if input.fonts.is_empty() || input.assets.is_empty() { return Err("a bundle carries its fonts and its icons".into()) }
    progress.phase(PackPhase::Packing);
    let (archive, ends) = encode_mtwb(spec, &entries).map_err(str::to_owned)?;
    progress.step(1, 1);
    let raw_bytes = u32::try_from(archive.len()).map_err(|_| "the bundle is larger than 4 GiB")?;
    let (br_level, gz_level) = profile.levels();
    progress.phase(PackPhase::Compressing);
    let (total, mut done) = ((BROTLI_COST + 1) * archive.len() as u64, 0);
    let mut br_params = brotli::enc::BrotliEncoderParams::default();
    br_params.quality = br_level as i32;
    br_params.lgwin = 22;
    // The archive is fed in 256 KiB pieces for progress; without size_hint Brotli locks its
    // hasher and context model to the first piece and misses H6 on multi-megabyte bundles.
    br_params.size_hint = archive.len();
    let mut br = brotli::CompressorWriter::with_params(Vec::new(), 1 << 16, &br_params);
    // Gzip: one member whose deflate stream is the four groups, each ended by a full flush.
    let mut gz = GZIP_HEADER.to_vec();
    let mut marks = [(0u32, 0u32); 3];
    let mut start = 0;
    for (group, &end) in ends.iter().enumerate() {
        // No flush comes between the pieces: they compress as one stretch of the stream.
        for piece in archive[start..end].chunks(BROTLI_PIECE) {
            br.write_all(piece).map_err(|e| format!("compressing the bundle: {e}"))?;
            done += BROTLI_COST * piece.len() as u64;
            progress.step(done, total);
        }
        gz.extend(makepad_fast_inflate::deflate::compress_part_to_vec(&archive[start..end], gz_level, group == 3));
        done += (end - start) as u64;
        progress.step(done, total);
        start = end;
        // The last group ends with each stream, not with a flush.
        if let Some(mark) = marks.get_mut(group) {
            br.flush().map_err(|e| format!("compressing the bundle: {e}"))?;
            *mark = (br.get_ref().len() as u32, gz.len() as u32);
        }
    }
    let br = br.into_inner();
    gz.extend_from_slice(&makepad_fast_inflate::crc32(&archive).to_le_bytes());
    gz.extend_from_slice(&raw_bytes.to_le_bytes());
    let files = [1, 1, input.fonts.len() as u32, input.assets.len() as u32];
    let mut raw_start = 0;
    let parts = (0..4).map(|i| {
        let (br_end, gz_end) = marks.get(i).copied().unwrap_or((br.len() as u32, gz.len() as u32));
        let part = BundlePartSummary { id: PART_IDS[i].into(), label: PART_LABELS[i].into(), files: files[i],
            raw_bytes: (ends[i] - raw_start) as u32, br_end, gz_end };
        raw_start = ends[i];
        part
    }).collect();
    let manifest = BundleManifest {
        format: spec.format.into(), sha256: sha256_hash(&archive), raw_bytes, br: Some(WireArtifact::of(&br)), gz: Some(WireArtifact::of(&gz)),
        chunk_bytes: BUNDLE_CHUNK_BYTES, build_id: input.build_id.clone(), parts, release_sig: None,
        // What it was built from is the builder's to say, before it commits.
        source_fingerprint: None,
    };
    Ok(PackedBundle { manifest, archive, br, gz })
}

/// Refuses a bundle whose Brotli form is over `max_br_bytes`: a lazy font or a debug build
/// slipped in.
pub fn verify_mtwb_budget(bundle: &PackedBundle, max_br_bytes: usize) -> Result<(), String> {
    if bundle.br.len() > max_br_bytes {
        return Err(format!("the bundle's Brotli form is {} bytes, over its budget of {max_br_bytes}", bundle.br.len()))
    }
    Ok(())
}

fn leb(bytes: &[u8], at: &mut usize) -> Option<usize> {
    let mut value = 0usize;
    for shift in (0..35).step_by(7) {
        let byte = *bytes.get(*at)?;
        *at += 1;
        value |= usize::from(byte & 127) << shift;
        if byte < 128 { return Some(value) }
    }
    None
}

/// The payload of the module's custom section `name`.
pub fn custom_section<'a>(wasm: &'a [u8], name: &str) -> Option<&'a [u8]> {
    if wasm.get(..8)? != b"\0asm\x01\0\0\0" { return None }
    let mut at = 8;
    while at < wasm.len() {
        let id = wasm[at];
        at += 1;
        let size = leb(wasm, &mut at)?;
        let end = at.checked_add(size).filter(|&end| end <= wasm.len())?;
        if id == 0 {
            let mut p = at;
            let len = leb(wasm, &mut p)?;
            let name_end = p.checked_add(len).filter(|&e| e <= end)?;
            if &wasm[p..name_end] == name.as_bytes() { return Some(&wasm[name_end..end]) }
        }
        at = end;
    }
    None
}

/// The font files the module lists, without the large fallback faces (they are fetched on a
/// glyph miss, and a peer-shipped client has no network to fetch with). The spec's faces when
/// the module lists nothing.
pub fn font_assets(spec: &BundleSpec, wasm: &[u8]) -> Vec<String> {
    let listed: Vec<String> = custom_section(wasm, FONT_ASSET_SECTION).and_then(|bytes| std::str::from_utf8(bytes).ok())
        .map(|text| text.lines().filter_map(|line| line.strip_prefix("asset=")).map(str::to_owned).collect()).unwrap_or_default();
    let mut fonts = if listed.is_empty() { spec.fonts.iter().map(|name| format!("makepad_widgets/resources/{name}")).collect() } else { listed };
    fonts.retain(|path| !spec.forbidden_fonts.iter().any(|font| path.contains(font)));
    fonts.sort();
    fonts.dedup();
    fonts
}

/// The fonts `wasm` lists and every asset of the spec, read from the source checkout under the
/// dependency paths the client asks for.
pub fn gather_resources(spec: &BundleSpec, workspace_root: &Path, wasm: &[u8]) -> Result<(Vec<(String, Vec<u8>)>, Vec<(String, Vec<u8>)>), String> {
    let mut fonts = Vec::new();
    for path in font_assets(spec, wasm) {
        let file = path.strip_prefix("makepad_widgets/").ok_or_else(|| format!("{path}: a font outside makepad_widgets"))?;
        fonts.push((path.clone(), fs::read(workspace_root.join("widgets").join(file)).map_err(|e| format!("reading {path}: {e}"))?));
    }
    let mut assets = Vec::new();
    for source in spec.assets {
        let failed = |e| format!("reading {}: {e}", source.prefix);
        for file in fs::read_dir(workspace_root.join(source.dir)).map_err(failed)? {
            let file = file.map_err(failed)?;
            let name = file.file_name();
            let Some(name) = name.to_str().filter(|name| source.takes(name)) else { continue };
            assets.push((format!("{}/{name}", source.prefix), fs::read(file.path()).map_err(failed)?));
        }
    }
    assets.sort();
    Ok((fonts, assets))
}

/// From a linked module to a packed bundle: reads the module's font list,
/// strips the module, makes the peer runtime and checks it against the module's exports,
/// gathers fonts and icons, archives and compresses. `progress` hears each phase begin and
/// each of its steps.
///
/// `mode` names the compiler and memory mode for the build id; `threaded`, when given, is the
/// memory mode the module must have.
pub fn pack_mtwb_from_linked_wasm(spec: &BundleSpec, workspace_root: &Path, linked_wasm: &Path, profile: PackProfile, mode: &str,
                                  threaded: Option<bool>, progress: &mut dyn PackProgress) -> Result<PackedBundle, String> {
    use std::time::{SystemTime, UNIX_EPOCH};
    const STEPS: u64 = 6;
    progress.phase(PackPhase::Optimizing);
    let linked = fs::read(linked_wasm).map_err(|e| format!("reading the linked module: {e}"))?;
    progress.step(1, STEPS);
    // The font list is a custom section: read it before the strip removes it.
    let (fonts, assets) = gather_resources(spec, workspace_root, &linked)?;
    progress.step(2, STEPS);
    let guarded = makepad_wasm_strip::wasm_guard_shared_memory(&linked)?;
    progress.step(3, STEPS);
    let wasm = makepad_wasm_strip::wasm_optimize_size(&guarded).map_err(|e| format!("stripping the module: {e:?}"))?;
    progress.step(4, STEPS);
    makepad_wasm_strip::wasm_validate(&wasm).map_err(|e| format!("invalid module: {e}"))?;
    progress.step(5, STEPS);
    let shared = makepad_web_pack::js::wasm_uses_shared_memory(&wasm)?;
    if threaded.is_some_and(|threaded| threaded != shared) {
        return Err("the module has the wrong memory mode for this build".into())
    }
    let host_js = host_runtime(workspace_root, shared)?;
    makepad_web_pack::js::check_exports(&host_js, &wasm)?;
    progress.step(STEPS, STEPS);
    let build_id = format!("{mode}-{}-{}", SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis(), std::process::id());
    let input = PackInput { host_js: host_js.into_bytes(), wasm, fonts, assets, build_id };
    let bundle = pack_mtwb_with(spec, &input, profile, progress)?;
    // Every bundle of a linked client is held to the budget, whoever packs it.
    verify_mtwb_budget(&bundle, spec.max_brotli_bytes)?;
    Ok(bundle)
}

static STAGE: AtomicU64 = AtomicU64::new(0);

/// A bundle whose four files are written under temporary names. Until [`StagedBundle::commit`]
/// the folder holds what it held: no bundle, or the whole bundle from before. Dropped
/// uncommitted (a failed or interrupted build), it takes its temporary files away.
pub struct StagedBundle {
    files: [String; 4],
    dir: PathBuf,
    stage: String,
}

impl StagedBundle {
    fn tmp(&self, name: &str) -> PathBuf { self.dir.join(format!("{}.{name}.tmp", self.stage)) }

    /// The commit. The old manifest goes first, so no reader pairs it with new files; then the
    /// archive and its compressed forms take their names, and the manifest last: with it the
    /// new bundle exists. A reader in between finds no bundle, never a torn one.
    pub fn commit(self) -> io::Result<()> {
        match fs::remove_file(self.dir.join(&self.files[3])) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        for name in &self.files { fs::rename(self.tmp(name), self.dir.join(name))?; }
        Ok(())
    }
}

impl Drop for StagedBundle {
    fn drop(&mut self) {
        for name in &self.files { let _ = fs::remove_file(self.tmp(name)); }
    }
}

fn is_stage_file(spec: &BundleSpec, name: &str) -> bool {
    name.strip_prefix('.').and_then(|name| name.strip_prefix(spec.stem)).is_some_and(|rest| rest.starts_with('.')) && name.ends_with(".tmp")
}

/// Removes the temporary files an earlier process left in `dir`.
pub fn remove_stale_stage_files(spec: &BundleSpec, dir: &Path) {
    let own = format!(".{}.{}.", spec.stem, std::process::id());
    let Ok(listing) = fs::read_dir(dir) else { return };
    for file in listing.flatten() {
        let name = file.file_name();
        if name.to_str().is_some_and(|name| is_stage_file(spec, name) && !name.starts_with(&own)) { let _ = fs::remove_file(file.path()); }
    }
}

/// Writes every file of `bundle` into `dir` under a temporary name and touches nothing else:
/// a bundle already there stays whole and served until `commit` replaces it.
pub fn stage_bundle(spec: &BundleSpec, dir: &Path, bundle: &PackedBundle) -> io::Result<StagedBundle> {
    fs::create_dir_all(dir)?;
    remove_stale_stage_files(spec, dir);
    let staged = StagedBundle { files: spec.files(), dir: dir.to_owned(), stage: format!(".{}.{}.{}", spec.stem, std::process::id(), STAGE.fetch_add(1, Ordering::Relaxed)) };
    // On the host the manifest also says what the bundle was built from.
    let meta_json = bundle.manifest.to_meta_json();
    let written: [&[u8]; 4] = [&bundle.archive, &bundle.br, &bundle.gz, meta_json.as_bytes()];
    for (name, bytes) in staged.files.iter().zip(written) {
        // A failure drops `staged`, which takes the temporary files away.
        let mut file = fs::File::create(staged.tmp(name))?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    Ok(staged)
}

/// Leaves only what browsers are sent, for a device short of space: the archive is in its
/// compressed forms already, and only a compiler needs its progress estimate.
pub fn keep_wire_forms(spec: &BundleSpec, dir: &Path) -> io::Result<()> {
    fs::remove_file(dir.join(spec.archive_file()))?;
    match fs::remove_file(dir.join(CLOSURE_FILE)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Stages and commits in one step.
pub fn write_bundle_atomic(spec: &BundleSpec, dir: &Path, bundle: &PackedBundle) -> io::Result<()> { stage_bundle(spec, dir, bundle)?.commit() }
