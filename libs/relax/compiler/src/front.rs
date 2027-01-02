//! A file's front-end arrays as an image (plans/memory-use.md, "Image design"): written once,
//! when the file is final (Program::map_image at its publication; a lazily parsed part before
//! ParsedFile::part publishes it), into the run's image store (cache/front_run.rs), and from
//! then on read through the mapping -- clean file pages instead of heap. Warm runs map the same
//! images (crate stores refer to them) and read them through the same functions (restore,
//! apply_part). RELAX_FRONT_VERIFY=1 compares every section with the parse it replaces.

use crate::arena::Arena;
use crate::image::{Reader, Writer};
use crate::packed::PackedToks;
use crate::parser::{FileSources, FileSrc, LazyFlags, ParsedFile};
use crate::source::SourceRegistry;
use crate::origin_table::{Table, Regions, Rules, Maps, Origins};
use std::sync::atomic::{AtomicU64, Ordering};

const S_SRC: u32 = 1;
const S_TOKS: u32 = 2;
const S_EXP_MAP: u32 = 3;
const S_TOK_ORIGIN: u32 = 4;
const S_RULES_EXP: u32 = 5;
const S_BODY_ORIGIN: u32 = 6;
const S_TOKEN_ORIGINS: u32 = 7;
const S_SOURCES: u32 = 8;
/// `Ast::gated_syntax` as (index in `GATED_SYNTAX`, position) pairs, after the tree's arrays
const S_GATED: u32 = 9;
/// `ParsedFile::pm_editions`, after the gated syntax
const S_PM_EDITIONS: u32 = 10;
/// `ParsedFile::numbering` of the parse the image holds (two u64 halves), after the editions: a
/// record made over a parse (its file metadata) is restored over that parse's image only
const S_NUMBERING: u32 = 11;
/// `ParsedFile::meta_origin` (substituted fragments' `$x` positions), after the numbering
const S_META_ORIGIN: u32 = 12;
/// LZ4-framed `pf.src` (authored source + macro expansion tail)
const S_SRC_LZ4: u32 = 13;
/// Immutable-disk-backed authored source `0..src_len` (verified by hash) + optional LZ4 expansion tail
const S_SRC_DISK: u32 = 14;
/// Compact lossless `PackedToks` (retained O(1) AST runs + authored patches + stream-split LZ4 expansion)
const S_TOKS_COMPACT: u32 = 15;
/// `ParsedFile::skeleton_lex` (one word, 0 or 1), then `ParsedFile::lazy_flags` as
/// (token index, flags) word pairs, after the meta origins (W2.3a)
const S_LAZY_FLAGS: u32 = 16;
/// tree arrays: 100 + index in AST_ARRAYS order
const S_AST: u32 = 100;

/// Only immutable external dependency paths (Cargo registry sources and rustup toolchains) may
/// omit authored bytes from `front_run` (`S_SRC_DISK`). Workspace/temp files stay self-contained
/// in `S_SRC_LZ4` so live reload (`reload::diff` reading `old.src` after an on-disk save) and
/// in-place edits never lose or corrupt prior source snapshots.
fn is_immutable_source_path(path: &str) -> bool {
    if path.contains("/.cargo/registry/src/")
        || path.contains("\\.cargo\\registry\\src\\")
        || path.contains("/.rustup/toolchains/")
        || path.contains("\\.rustup\\toolchains\\")
    {
        return true;
    }
    let p = std::path::Path::new(path);
    // published crates' sources: the cargo home's registry and Relax's own (dirs::registry_dirs)
    if crate::dirs::registry_dirs().iter().any(|d| p.starts_with(d)) {
        return true;
    }
    // std's sources, when no one edits them here: outside the workspace, or a read-only file
    let std_dir = crate::std_dir();
    if !p.starts_with(&std_dir) {
        return false;
    }
    !std::path::Path::new(&std_dir).starts_with(crate::dirs::workspace_dir())
        || std::fs::metadata(p).is_ok_and(|m| m.permissions().readonly())
}

/// Whether the file image `r` holds `src` as the start of its source, in any of the forms an
/// image keeps it (raw, LZ4-framed, or left on the disk under its hash).
pub(crate) fn image_matches_src(r: &Reader, src: &[u8]) -> bool {
    if let Some(raw) = r.slice::<u8>(0, S_SRC) {
        return raw.starts_with(src);
    }
    if let Some(frame) = r.bytes(0, S_SRC_LZ4) {
        return crate::lz4::validated_len(frame, u32::MAX as usize).is_some_and(|n| n >= src.len())
            && crate::lz4::decompress_framed_prefix(frame, src.len()).as_deref() == Some(src);
    }
    let Some((dpath, dhash, dsrc_len, dext_len, dext_lz4, dext_bytes)) = r.bytes(0, S_SRC_DISK).and_then(decode_disk_src) else { return false };
    let authored = dsrc_len as usize;
    if src.len() < authored {
        // a shorter prefix: the hash covers the whole authored text, read from where it stays
        return std::fs::read(dpath).is_ok_and(|disk| disk.len() == authored && crate::crate_image::file_hash(dpath, &disk) == dhash && disk.starts_with(src));
    }
    if crate::crate_image::file_hash(dpath, &src[..authored]) != dhash {
        return false;
    }
    let tail = &src[authored..];
    if tail.is_empty() {
        return true;
    }
    if tail.len() > dext_len as usize {
        return false;
    }
    if dext_lz4 {
        crate::lz4::decompress_framed_prefix(dext_bytes, tail.len()).as_deref() == Some(tail)
    } else {
        dext_bytes.starts_with(tail)
    }
}

/// Whether the file image `r` holds `toks` as the start of its tokens (raw or compact; a compact
/// section reads its authored tokens back from the image's own source).
pub(crate) fn image_matches_toks(r: &Reader, toks: &[crate::lexer::Tok]) -> bool {
    let packed = match r.slice::<u32>(1, S_TOKS) {
        Some(words) => PackedToks::mapped(words),
        None => r.slice::<u32>(1, S_TOKS_COMPACT).and_then(|words| {
            // (the compact header's fourth word: the authored source length it was made over)
            let src_len = *words.get(3)?;
            crate::compact_toks::mapped_compact(words, Some(image_src(r, src_len)?), Some(src_len), false)
        }),
    };
    packed.is_some_and(|packed| packed.len() >= toks.len() && packed.iter().take(toks.len()).eq(toks.iter().copied()))
}

/// The source of the file image `r` whose authored text is `src_len` bytes, checked as an
/// uncertified restore checks it (a source left on the disk is read and hashed).
fn image_src(r: &Reader, src_len: u32) -> Option<FileSrc> {
    if let Some(raw) = r.slice::<u8>(0, S_SRC) {
        return (src_len as usize <= raw.len()).then(|| FileSrc::mapped(raw));
    }
    if let Some(frame) = r.bytes(0, S_SRC_LZ4) {
        let total_len = crate::lz4::validated_len(frame, u32::MAX as usize)?;
        return (src_len as usize <= total_len).then(|| FileSrc::lz4(frame, src_len as usize, total_len, None));
    }
    let (dpath, dhash, dsrc_len, dext_len, dext_lz4, dext_bytes) = decode_disk_src(r.bytes(0, S_SRC_DISK)?)?;
    if dsrc_len != src_len || dext_lz4 && crate::lz4::validated_len(dext_bytes, dext_len as usize) != Some(dext_len as usize) {
        return None;
    }
    let disk = std::fs::read(dpath).ok()?;
    if disk.len() != dsrc_len as usize || crate::crate_image::file_hash(dpath, &disk) != dhash {
        return None;
    }
    Some(FileSrc::disk(dpath, dhash, dsrc_len as usize, dext_len as usize, dext_lz4, dext_bytes, None))
}

fn encode_disk_src(path: &str, hash: u128, src_len: u32, ext_len: u32, ext_lz4: bool, ext_bytes: &[u8]) -> Vec<u8> {
    let pb = path.as_bytes();
    let mut out = Vec::with_capacity(32 + pb.len() + ext_bytes.len());
    out.extend_from_slice(&src_len.to_le_bytes());
    out.extend_from_slice(&ext_len.to_le_bytes());
    out.extend_from_slice(&(ext_lz4 as u32).to_le_bytes());
    out.extend_from_slice(&hash.to_le_bytes());
    out.extend_from_slice(&(pb.len() as u32).to_le_bytes());
    out.extend_from_slice(pb);
    out.extend_from_slice(ext_bytes);
    out
}

fn decode_disk_src(bytes: &'static [u8]) -> Option<(&'static str, u128, u32, u32, bool, &'static [u8])> {
    if bytes.len() < 32 {
        return None;
    }
    let src_len = u32::from_le_bytes(bytes[0..4].try_into().ok()?);
    let ext_len = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
    let flags = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
    if flags > 1 {
        return None;
    }
    let ext_lz4 = flags == 1;
    let hash = u128::from_le_bytes(bytes[12..28].try_into().ok()?);
    let plen = u32::from_le_bytes(bytes[28..32].try_into().ok()?) as usize;
    let pend = 32usize.checked_add(plen)?;
    if pend > bytes.len() {
        return None;
    }
    let path = std::str::from_utf8(&bytes[32..pend]).ok()?;
    let ext_bytes = &bytes[pend..];
    if ext_len == 0 && !ext_bytes.is_empty() {
        return None;
    }
    if !ext_lz4 && ext_bytes.len() != ext_len as usize {
        return None;
    }
    Some((path, hash, src_len, ext_len, ext_lz4, ext_bytes))
}

fn write_src_section<'a>(w: &mut Writer<'a>, pf: &'a ParsedFile, force_disk: bool) {
    if let Some(frame) = pf.src.lz4_frame() {
        w.add_mapped(S_SRC_LZ4, frame);
        return;
    }
    if let Some((path, hash, ext_len, ext_lz4, ext_bytes)) = pf.src.disk_backing() {
        w.add_bytes(S_SRC_DISK, encode_disk_src(path, hash, pf.src_len, ext_len as u32, ext_lz4, ext_bytes));
        return;
    }
    if !pf.token_input && pf.line_origins.0.is_empty() && (force_disk || pf.src_len >= 512) {
        if let Some((path, hash)) = pf.source_hash.get() {
            if (force_disk || is_immutable_source_path(path))
                && std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() == pf.src_len as u64)
            {
                let authored = &pf.src[..pf.src_len as usize];
                let verified_disk = !force_disk && pf.sources.as_ref().is_some_and(|s| s.is_disk_snapshot(path, authored));
                if verified_disk || std::fs::read(path).ok().as_deref() == Some(authored) {
                    let ext = &pf.src[pf.src_len as usize..];
                    let ext_len = ext.len() as u32;
                    let (ext_lz4, ext_bytes): (bool, std::borrow::Cow<'_, [u8]>) = if ext.len() > 64 {
                        let f = crate::lz4::compress_framed(ext);
                        if f.len() + 8 < ext.len() {
                            (true, std::borrow::Cow::Owned(f))
                        } else {
                            (false, std::borrow::Cow::Borrowed(ext))
                        }
                    } else {
                        (false, std::borrow::Cow::Borrowed(ext))
                    };
                    let rec = encode_disk_src(path, *hash, pf.src_len, ext_len, ext_lz4, &ext_bytes);
                    if force_disk || rec.len().div_ceil(8) < pf.src.len().div_ceil(8) {
                        w.add_bytes(S_SRC_DISK, rec);
                        return;
                    }
                }
            }
        }
    }
    if pf.src.len() > 256 {
        let frame = crate::lz4::compress_framed(&pf.src);
        if frame.len().div_ceil(8) < pf.src.len().div_ceil(8) {
            w.add_bytes(S_SRC_LZ4, frame);
            return;
        }
    }
    w.add(S_SRC, &pf.src);
}

fn write_toks_section<'a>(w: &mut Writer<'a>, pf: &'a ParsedFile) {
    if pf.toks.is_sparse() {
        w.add_owned(S_TOKS_COMPACT, pf.toks.words());
        return;
    }
    if pf.toks.len() > 64 {
        let full_src = &pf.src[..];
        let compact = if !pf.token_input {
            let auth = &full_src[..(pf.src_len as usize).min(full_src.len())];
            let patches = (pf.authored_n > 0).then_some((pf.authored_n, pf.authored_patches.as_ref(), pf.edition, pf.src_len));
            crate::compact_toks::encode_compact_lexed(&pf.toks, &pf.ast, 0, Some((auth, pf.edition)), patches, Some(full_src), pf.skeleton_lex)
        } else {
            crate::compact_toks::encode_compact(&pf.toks, &pf.ast, 0, None, None, Some(full_src))
        };
        if compact.len() < pf.toks.words().len() {
            w.add_owned(S_TOKS_COMPACT, &compact);
            return;
        }
    }
    w.add(S_TOKS, pf.toks.words());
}

fn read_toks_section(
    r: &Reader,
    index: usize,
    raw_id: u32,
    compact_id: u32,
    src: Option<FileSrc>,
    expected_src_len: Option<u32>,
    certified: bool,
) -> Option<PackedToks> {
    if let Some(words) = r.slice::<u32>(index, raw_id) {
        return PackedToks::mapped(words);
    }
    if let Some(words) = r.slice::<u32>(index, compact_id) {
        return crate::compact_toks::mapped_compact(words, src, expected_src_len, certified);
    }
    None
}

/// The tree's arrays (every Ast arena), in section order.
macro_rules! ast_arrays {
    ($m:ident) => {
        $m!(
            hot exprs: Expr, hot pats: Pat, hot tys: Ty, hot blocks: Block, hot root_attrs: Attr,
            hot root_items: ItemId, cold mac_args: MacArgs, hot path_segs: PathSeg, hot stmts: Stmt,
            hot expr_lists: ExprId, hot pat_lists: PatId, hot ty_lists: TyId, cold field_exprs: FieldExpr,
            cold arms: Arm, cold closure_params: ClosureParam, cold field_pats: FieldPat, cold qselfs: QSelf,
            cold generic_args: GenericArgs, cold fn_ptrs: FnPtr, cold generic_arg_lists: GenericArg,
            cold bounds: Bound, cold generic_params: GenericParam, cold ident_lists: Ident, hot attrs: Attr,
            cold asm_ops: AsmOp, hot items: Item, hot fn_sigs: FnSig, cold params: Param,
            cold field_defs: FieldDef, cold variants: Variant, cold use_trees: UseTree, cold item_lists: ItemId,
            cold where_preds: WherePred, cold method_calls: MethodCallRow, cold for_exprs: ForRow,
            cold closure_exprs: ClosureRow, cold struct_exprs: StructRow, cold mac_calls: MacCall,
            cold while_exprs: WhileRow, cold let_stmts: LetStmt, cold attrs_stmts: AttrsStmt,
            cold use_items: UseItem, cold struct_items: StructItem, cold union_items: UnionItem,
            cold enum_items: EnumItem, cold stmt_attrs: AttrsStmt, cold alias_items: TypeAliasItem,
            cold trait_items: TraitItem, cold trait_alias_items: TraitAliasItem, cold impl_items: ImplItem,
            cold foreign_mods: ForeignModItem, cold vis_paths: Path, cold generic_bindings: GenericBindingRow,
            cold generic_constraints: GenericConstraintRow, cold paren_args: ParenArgsRow,
            cold block_attrs: BlockAttrsRow, cold tuple_struct_pats: TupleStructPatRow,
            cold struct_pats: StructPatRow, cold path_seg_overflow: PathSegOverflow,
            cold expr_hi_overflow: SpanOverflow
        )
    };
}

macro_rules! ast_slice {
    (hot, $a:expr, $f:ident) => { &$a.$f[..] };
    (cold, $a:expr, $f:ident) => { $a.cold().map_or(&[][..], |c| &c.$f[..]) };
}

macro_rules! arena_bytes {
    (hot, $a:expr, $f:ident) => { $a.$f.heap_bytes() };
    (cold, $a:expr, $f:ident) => { $a.cold().map_or(0, |c| c.$f.heap_bytes()) };
}

macro_rules! map_array {
    (hot, $a:expr, $f:ident, $slice:expr) => { $a.$f = Arena::Mapped($slice) };
    (cold, $a:expr, $f:ident, $slice:expr) => {{
        let slice = $slice;
        if !slice.is_empty() {
            $a.cold_mut().$f = Arena::Mapped(slice);
        } else if let Some(c) = $a.cold_mut_if_present() {
            c.$f = Arena::Mapped(slice);
        }
    }};
}

pub static MAPPED_FILES: AtomicU64 = AtomicU64::new(0);
pub static MAPPED_BYTES: AtomicU64 = AtomicU64::new(0);
pub static RECORDED_FILES: AtomicU64 = AtomicU64::new(0);
pub static RECORDED_BYTES: AtomicU64 = AtomicU64::new(0);
/// images found but not used (another parse result: a bug or a stale store)
pub static MISMATCHED: AtomicU64 = AtomicU64::new(0);

// Like the stores behind a restored parse, the anonymous backing must outlive
// the whole run, including any registry or shared parse that outlives its unit.
static PRECOMPILE_FILES: relax_session::sync::Mutex<Vec<crate::pack::Bytes>> = relax_session::sync::Mutex::new(Vec::new());

/// Keep the installer's immutable arrays pageable. No path is reopened after
/// parsing, even if a diagnostic needs expansion text after a concurrent edit.
pub(crate) fn spill_precompile_files(prog: &mut crate::program::Program, dir: &std::path::Path) -> std::io::Result<()> {
    // A few generated sources are as long as hundreds of others: share out their bytes, not the files.
    let size = |pf: &std::sync::Arc<ParsedFile>| if spills(pf) && std::sync::Arc::strong_count(pf) == 1 { pf.src.len() + 4 * pf.toks.words().len() } else { 0 };
    let per = prog.files.iter().map(size).sum::<usize>().div_ceil(crate::cache::pass_threads(prog.files.len())).max(1);
    let result = crate::pool::scope(|scope| {
        // Precompile has joined its parse workers and keeps no live test world.
        // Retire alongside the spill, joined before the loader starts run-trim.
        // A busy world stays for the loader's normal flush and free.
        if crate::cache::PoolBackendMode::selected() == crate::cache::PoolBackendMode::PoolV2 && crate::pmhost::world_alive() {
            scope.spawn(crate::pmhost::free_world);
        }
        let mut jobs = Vec::new();
        let mut rest = &mut prog.files[..];
        while !rest.is_empty() {
            let mut bytes = 0;
            let n = rest.iter().take_while(|pf| { let more = bytes < per; bytes += size(pf); more }).count();
            let (chunk, after) = rest.split_at_mut(n);
            rest = after;
            jobs.push(scope.spawn(move || spill_files(chunk, dir)));
        }
        let mut result = Ok(());
        for job in jobs {
            result = result.and(job.join().unwrap_or_else(|e| std::panic::resume_unwind(e)));
        }
        result
    });
    for (i, pf) in prog.files.iter().enumerate() {
        if pf.src.is_mapped() {
            prog.share_mapped_source(&prog.file_paths[i], prog.file_crate[i], pf);
        }
    }
    result
}

fn spills(pf: &ParsedFile) -> bool { !pf.src.is_mapped() && !pf.toks.is_mapped() }

fn spill_files(chunk: &mut [std::sync::Arc<ParsedFile>], dir: &std::path::Path) -> std::io::Result<()> {
    use crate::ast::*;
    let mut files: Vec<_> = chunk.iter_mut().filter_map(std::sync::Arc::get_mut)
        .filter(|pf| spills(pf)).map(|pf| (pf, 0..0)).collect();
    if files.is_empty() { return Ok(()); }
    let mut end = 0;
    let backing = crate::pack::Scratch::default().append(dir, |out| {
        // (a parse is many short arrays, and each write that outgrows the buffer is a system call)
        let mut out = std::io::BufWriter::with_capacity(1 << 20, out);
        for (pf, range) in &mut files {
            let mut w = Writer::default();
            w.add(S_SRC, &pf.src);
            w.add(S_TOKS, pf.toks.words());
            write_ast(&mut w, &pf.ast);
            w.write_to(&mut out)?;
            *range = end..end + w.len();
            end = range.end;
        }
        std::io::Write::flush(&mut out)
    })?;
    // SAFETY: Scratch owns an immutable, unlinked file. Pin the mapping
    // through run_end, which resets it only after every reader has retired.
    let bytes = unsafe { std::slice::from_raw_parts(backing.as_ptr(), backing.len()) };
    {
        let _keep = crate::zone_alloc::kept();
        PRECOMPILE_FILES.lock().unwrap_or_else(|e| e.into_inner()).push(backing);
    }
    for (pf, range) in files {
        let r = Reader::new(&bytes[range]).expect("private parse image");
        pf.src = FileSrc::mapped(r.bytes(0, S_SRC).unwrap());
        pf.toks = PackedToks::mapped(r.slice(1, S_TOKS).unwrap()).unwrap().into();
        let mut k = 2;
        macro_rules! map {
            ($($loc:ident $f:ident: $t:ident),*) => {
                $(
                    let rows = r.slice::<$t>(k, S_AST + k as u32 - 2).unwrap();
                    map_array!($loc, pf.ast, $f, rows);
                    k += 1;
                )*
            };
        }
        ast_arrays!(map);
        let _ = k;
    }
    Ok(())
}

fn mismatch(path: &str, section: &str) -> bool {
    MISMATCHED.fetch_add(1, Ordering::Relaxed);
    if crate::preload::trace() {
        eprintln!("relax front mismatch: {} {}", path, section);
    }
    false
}

pub fn verify() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("RELAX_FRONT_VERIFY").map_or(false, |v| v == "1"))
}

/// A loaded file as metadata names it.
pub(crate) struct FileRow {
    /// SHA-256 of its own source, without the expansions after it.
    pub source: [u8; 32],
    /// The module its items are in. Two modules can load one path.
    pub module: Option<u32>,
    /// A macro call parsed again on its own, with positions of its own.
    pub fragment: bool,
}

/// SHA-256 of each immutable authored prefix. A recipe only needs the
/// original sources. A full file manifest includes expansion fragments.
pub(crate) fn source_digests(prog: &crate::program::Program, include_fragments: bool) -> impl Iterator<Item = (usize, [u8; 32])> + '_ {
    let start = std::time::Instant::now();
    let files = prog.files.iter().enumerate().filter(move |(f, _)| include_fragments || !prog.front_macro_fragments.contains(f));
    let pending: Vec<_> = files.clone().filter_map(|(_, pf)| (!pf.src.has_authored_sha256(pf.src_len)).then_some(pf.as_ref())).collect();
    let digest = |pf: &ParsedFile| pf.src.authored_sha256(pf.src_len, makepad_core_util::sha256::sha256);
    let hash = |part: &[&ParsedFile]| for pf in part { digest(pf); };
    let workers = crate::cache::pass_threads(pending.len());
    if workers > 1 {
        // Generated source sizes vary widely. Divide by bytes and keep file order.
        let bytes: u64 = pending.iter().map(|pf| pf.src_len as u64).sum();
        let per = bytes.div_ceil(workers as u64).max(1);
        crate::pool::scope(|scope| {
            let mut rest = pending.as_slice();
            loop {
                let mut size = 0;
                let Some(end) = rest.iter().position(|pf| { size += pf.src_len as u64; size >= per }) else { break };
                if end + 1 == rest.len() { break; }
                let (part, tail) = rest.split_at(end + 1);
                scope.spawn(move || hash(part));
                rest = tail;
            }
            hash(rest);
        });
    } else { hash(&pending); }
    if !pending.is_empty() && crate::preload::trace() {
        eprintln!("boot-trace: codedb: hash {} files {:.1} ms", pending.len(), start.elapsed().as_secs_f64() * 1e3);
    }
    files.map(move |(i, pf)| (i, digest(pf)))
}

/// Every loaded file, by file index.
pub(crate) fn file_manifest(prog: &crate::program::Program) -> Vec<FileRow> {
    let mut rows: Vec<FileRow> = source_digests(prog, true).map(|(f, source)| FileRow {
        source, module: None, fragment: prog.front_macro_fragments.contains(&f),
    }).collect();
    let mut note = |file: u32, module: u32| if let Some(row) = rows.get_mut(file as usize) { row.module.get_or_insert(module); };
    for (m, md) in prog.mods.iter().enumerate() {
        let inner = md.lexical_parent.is_some() || md.parent_mod.is_some_and(|p| prog.mods[p as usize].file == md.file);
        if !inner { note(md.file, m as u32); }
    }
    for d in prog.defs.iter() { note(d.file, d.scope); }
    rows
}

/// The image of a loaded file (its arrays as they are after the load; the lazily parsed part
/// is not in it).
pub fn encode(pf: &ParsedFile) -> Vec<u8> {
    image(pf).finish()
}

pub fn image(pf: &ParsedFile) -> Writer<'_> {
    image_inner(pf, false)
}

fn image_inner(pf: &ParsedFile, force_disk: bool) -> Writer<'_> {
    let mut w = Writer::default();
    write_src_section(&mut w, pf, force_disk);
    write_toks_section(&mut w, pf);
    w.add(S_EXP_MAP, pf.exp_map.bytes());
    w.add(S_TOK_ORIGIN, pf.tok_origin.bytes());
    w.add(S_RULES_EXP, pf.rules_exp.bytes());
    w.add(S_BODY_ORIGIN, pf.body_origin.bytes());
    let mut local = LocalSources::default();
    local.number(&pf.token_origins);
    local.add_origins(&mut w, S_TOKEN_ORIGINS, &pf.token_origins);
    w.add_chunks(S_SOURCES, source_chunks(pf, &local, &pf.token_origins));
    let a = &pf.ast;
    write_ast(&mut w, a);
    w.add_owned(S_GATED, &gated_words(a));
    w.add(S_PM_EDITIONS, pf.pm_editions.bytes());
    let n = pf.numbering();
    w.add_owned(S_NUMBERING, &[n as u64, (n >> 64) as u64]);
    w.add(S_META_ORIGIN, pf.meta_origin.bytes());
    w.add_owned(S_LAZY_FLAGS, &lazy_flag_words(pf));
    w
}

fn write_ast<'a>(w: &mut Writer<'a>, a: &'a crate::ast::Ast) {
    let mut k = 0u32;
    macro_rules! put {
        ($($loc:ident $f:ident: $t:ident),*) => {
            $( w.add(S_AST + k, ast_slice!($loc, a, $f)); k += 1; )*
        };
    }
    ast_arrays!(put);
    let _ = k;
}

fn lazy_flag_words(pf: &ParsedFile) -> Vec<u32> {
    let mut words = Vec::with_capacity(1 + 2 * pf.lazy_flags.len());
    words.push(pf.skeleton_lex as u32);
    for (tok, flags) in pf.lazy_flags.iter() {
        words.push(tok);
        words.push(flags as u32);
    }
    words
}

/// (`skeleton_lex`, `lazy_flags`) of an `S_LAZY_FLAGS` section
fn read_lazy_flags(words: &'static [u32]) -> Option<(bool, LazyFlags)> {
    let (&skeleton, pairs) = words.split_first()?;
    if skeleton > 1 || pairs.len() % 2 != 0 || (skeleton == 0 && !pairs.is_empty())
        || pairs.chunks_exact(2).any(|p| p[1] > u16::MAX as u32) {
        return None;
    }
    Some((skeleton == 1, LazyFlags::Mapped(pairs)))
}

/// Heap capacity retired by the main image (parts are accounted separately).
pub fn heap_bytes(pf: &ParsedFile) -> usize {
    let mut n = pf.src.heap_bytes() + pf.toks.heap_bytes() + pf.exp_map.heap_bytes()
        + pf.tok_origin.heap_bytes() + pf.token_origins.heap_bytes() + pf.rules_exp.heap_bytes() + pf.body_origin.heap_bytes() + pf.meta_origin.heap_bytes() + pf.pm_editions.heap_bytes();
    macro_rules! count { ($($loc:ident $f:ident: $t:ident),*) => { $( n += arena_bytes!($loc, pf.ast, $f); )* }; }
    ast_arrays!(count);
    n
}

/// Makes `pf`'s arrays slices of its image when the image holds the same parse; false
/// otherwise (`pf` unchanged).
pub fn apply(path: &str, pf: &mut ParsedFile, img: &'static [u8]) -> bool {
    use crate::ast::*;
    let Some(r) = Reader::new(img) else { return false };
    macro_rules! read {
        ($ty:ty, $index:expr, $id:expr, $section:literal) => {
            match r.slice::<$ty>($index, $id) {
                Some(x) => x,
                None => return mismatch(path, $section),
            }
        };
    }
    let v = verify();
    let (mut src, keep_cold_src) = if let Some(raw) = r.slice::<u8>(0, S_SRC) {
        if raw != &pf.src[..] {
            return mismatch(path, "src");
        }
        (FileSrc::mapped(raw), false)
    } else if let Some(frame) = r.bytes(0, S_SRC_LZ4) {
        let Some(total_len) = crate::lz4::validated_len(frame, u32::MAX as usize) else {
            return mismatch(path, "src");
        };
        if total_len != pf.src.len() {
            return mismatch(path, "src");
        }
        if v && crate::lz4::decompress_framed(frame, total_len).as_deref() != Some(&pf.src[..]) {
            return mismatch(path, "src");
        }
        (FileSrc::lz4(frame, pf.src_len as usize, total_len, None), true)
    } else if let Some(rec) = r.bytes(0, S_SRC_DISK) {
        let Some((dpath, dhash, dsrc_len, dext_len, dext_lz4, dext_bytes)) = decode_disk_src(rec) else {
            return mismatch(path, "src");
        };
        if dsrc_len != pf.src_len || (dsrc_len as usize + dext_len as usize) != pf.src.len() {
            return mismatch(path, "src");
        }
        if crate::crate_image::file_hash(dpath, &pf.src[..pf.src_len as usize]) != dhash {
            return mismatch(path, "src");
        }
        if v {
            let ext = &pf.src[pf.src_len as usize..];
            if dext_lz4 {
                if crate::lz4::decompress_framed(dext_bytes, dext_len as usize).as_deref() != Some(ext) {
                    return mismatch(path, "src");
                }
            } else if dext_bytes != ext {
                return mismatch(path, "src");
            }
        } else if dext_lz4 && crate::lz4::validated_len(dext_bytes, dext_len as usize) != Some(dext_len as usize) {
            return mismatch(path, "src");
        }
        (FileSrc::disk(dpath, dhash, dsrc_len as usize, dext_len as usize, dext_lz4, dext_bytes, None), true)
    } else {
        return mismatch(path, "src");
    };
    let Some(toks) = read_toks_section(&r, 1, S_TOKS, S_TOKS_COMPACT, Some(src.clone()), Some(pf.src_len), false) else {
        return mismatch(path, "toks");
    };
    let Some(em) = Table::<Regions>::mapped(read!(u8, 2, S_EXP_MAP, "exp_map")) else { return mismatch(path, "exp_map") };
    let Some(to) = Table::<Maps>::mapped(read!(u8, 3, S_TOK_ORIGIN, "tok_origin")) else { return mismatch(path, "tok_origin") };
    let Some(re) = Table::<Rules>::mapped(read!(u8, 4, S_RULES_EXP, "rules_exp")) else { return mismatch(path, "rules_exp") };
    let Some(bo) = Table::<Maps>::mapped(read!(u8, 5, S_BODY_ORIGIN, "body_origin")) else { return mismatch(path, "body_origin") };
    let origins = read!(u8, 6, S_TOKEN_ORIGINS, "token_origins");
    let sources = read!(u8, 7, S_SOURCES, "sources");
    let Some(origins) = restore_origins(origins, sources, &mut pf.sources, false) else { return mismatch(path, "sources"); };
    macro_rules! check {
        ($mapped:expr, $parsed:expr, $same:expr, $section:literal) => {
            if $mapped.len() != $parsed.len() { return mismatch(path, concat!($section, ".len")); }
            if v && !$same { return mismatch(path, $section); }
        };
    }
    check!(toks, pf.toks, toks.same_tokens(&pf.toks), "toks");
    check!(em, pf.exp_map, em == pf.exp_map, "exp_map");
    check!(to, pf.tok_origin, to == pf.tok_origin, "tok_origin");
    check!(re, pf.rules_exp, re == pf.rules_exp, "rules_exp");
    check!(bo, pf.body_origin, bo == pf.body_origin, "body_origin");
    if origins != pf.token_origins { return mismatch(path, "token_origins"); }
    // the tree's arrays: same lengths (and, verifying, the same nodes)
    let a = &pf.ast;
    let mut k = 0usize;
    macro_rules! get {
        ($($loc:ident $f:ident: $t:ident),*) => {
            ($( {
                let Some(x) = r.slice::<$t>(8 + k, S_AST + k as u32) else { return mismatch(path, concat!("ast.", stringify!($f))); };
                let parsed = ast_slice!($loc, a, $f);
                if x.len() != parsed.len() { return mismatch(path, concat!("ast.", stringify!($f), ".len")); }
                if v && format!("{:?}", x) != format!("{:?}", parsed) { return mismatch(path, concat!("ast.", stringify!($f))); }
                k += 1;
                x
            }, )*)
        };
    }
    let got = ast_arrays!(get);
    let Some(gated) = r.slice::<u32>(8 + k, S_GATED).and_then(GatedSyntax::decode) else { return mismatch(path, "gated"); };
    if gated != a.gated_syntax() { return mismatch(path, "gated"); }
    let Some(pe) = r.slice::<u8>(9 + k, S_PM_EDITIONS).and_then(Table::<Regions>::mapped) else { return mismatch(path, "pm_editions") };
    check!(pe, pf.pm_editions, pe == pf.pm_editions, "pm_editions");
    let numbering = match r.slice::<u64>(10 + k, S_NUMBERING) {
        Some(&[lo, hi]) => lo as u128 | (hi as u128) << 64,
        _ => return mismatch(path, "numbering"),
    };
    if numbering != pf.numbering() {
        return mismatch(path, "numbering");
    }
    let Some(mo) = r.slice::<u8>(11 + k, S_META_ORIGIN).and_then(Table::<Maps>::mapped) else { return mismatch(path, "meta_origin") };
    check!(mo, pf.meta_origin, mo == pf.meta_origin, "meta_origin");
    match r.slice::<u32>(12 + k, S_LAZY_FLAGS).and_then(read_lazy_flags) {
        Some((skeleton, flags)) if skeleton == pf.skeleton_lex && pf.lazy_flags == flags => {}
        _ => return mismatch(path, "lazy_flags"),
    }
    let mut before = pf.src.heap_bytes() + pf.toks.heap_bytes() + pf.exp_map.heap_bytes() + pf.tok_origin.heap_bytes() + pf.token_origins.heap_bytes() + pf.rules_exp.heap_bytes() + pf.body_origin.heap_bytes() + pf.meta_origin.heap_bytes() + pf.pm_editions.heap_bytes();
    if keep_cold_src {
        // Cold parse already owns its source bytes; keep them in the deferred OnceLock so cold
        // check never re-decompresses what it just wrote (settle_rebuild replaces with warm empty).
        if let Some(owned) = pf.src.take_owned_vec() {
            src.populate_cold(owned);
        }
        before = before.saturating_sub(src.heap_bytes());
    }
    pf.src = src;
    pf.toks = toks.into();
    pf.exp_map = em;
    pf.tok_origin = to;
    pf.rules_exp = re;
    pf.body_origin = bo;
    pf.meta_origin = mo;
    pf.pm_editions = pe;
    // (a table the image renumbered is the run's own again: heap, not mapped)
    before = before.saturating_sub(origins.heap_bytes());
    pf.token_origins = origins;
    let a = &mut pf.ast;
    macro_rules! set {
        ($($loc:ident $f:ident: $t:ident),*) => {
            let ($($f,)*) = got;
            $( before += arena_bytes!($loc, a, $f); map_array!($loc, a, $f, $f); )*
        };
    }
    ast_arrays!(set);
    MAPPED_FILES.fetch_add(1, Ordering::Relaxed);
    MAPPED_BYTES.fetch_add(before as u64, Ordering::Relaxed);
    true
}

/// part image sections
const P_EXT: u32 = 200;
const P_TOKS: u32 = 201;
const P_EXP_MAP: u32 = 202;
const P_TOK_ORIGIN: u32 = 203;
/// (item, block, expr lo, expr hi, pat lo, pat hi) per skipped body
const P_BODIES: u32 = 204;
const P_BASE: u32 = 205;
const P_TOKEN_ORIGINS: u32 = 206;
const P_SOURCES: u32 = 207;
const P_RULES_EXP: u32 = 208;
const P_BODY_ORIGIN: u32 = 209;
const P_PM_EDITIONS: u32 = 210;
/// `Ast::gated_syntax` of the part's bodies (S_GATED's pairs), after the editions
const P_GATED: u32 = 211;
const P_EXT_LZ4: u32 = 212;
const P_TOKS_COMPACT: u32 = 213;
const P_AST: u32 = 300;

pub static PARTS_MAPPED: AtomicU64 = AtomicU64::new(0);
pub static PARTS_RECORDED: AtomicU64 = AtomicU64::new(0);

/// Collected files with a deferred segment, actual first demands, and misses
/// that went through parse_part (also included in parser::LAZY_PARSED).
pub(crate) static PARTS_DEFERRED: AtomicU64 = AtomicU64::new(0);
pub(crate) static PART_DEMANDS: AtomicU64 = AtomicU64::new(0);
pub(crate) static PART_FALLBACKS: AtomicU64 = AtomicU64::new(0);

/// The image of a file's lazily parsed bodies (tests: the published part).
pub fn encode_part(pf: &ParsedFile) -> Option<Vec<u8>> {
    Some(part_image(pf, pf.part.get()?, pf.ast.part.get()?)?.finish())
}

/// Whether a part gets an image: one segment whose bodies all parsed and made no item (a
/// part with a parse error stays the parser's).
fn part_qualifies(fp: &crate::parser::FilePart, a: &crate::ast::Ast) -> bool {
    !fp.bodies.is_empty() && fp.next.get().is_none() && fp.bodies.iter().all(|(_, r)| r.is_ok()) && a.items.is_empty()
}

/// The image of part `fp` (with its AST part `a`) of `pf`, if it qualifies.
pub fn part_image<'a>(pf: &'a ParsedFile, fp: &'a crate::parser::FilePart, a: &'a crate::ast::Ast) -> Option<Writer<'a>> {
    if !part_qualifies(fp, a) { return None; }
    let mut bodies: Vec<u32> = Vec::new();
    for (item, r) in fp.bodies.iter() {
        let (b, rg) = r.ok()?;
        bodies.extend_from_slice(&[item, b.0, rg[0], rg[1], rg[2], rg[3]]);
    }
    let mut w = Writer::default();
    if let Some(frame) = fp.ext.frame() {
        w.add_mapped(P_EXT_LZ4, frame);
    } else {
        let frame = (fp.ext.len() > 8).then(|| crate::lz4::compress_framed(&fp.ext));
        if let Some(frame) = frame.filter(|f| f.len().div_ceil(8) < fp.ext.len().div_ceil(8)) {
            w.add_bytes(P_EXT_LZ4, frame);
        } else {
            w.add(P_EXT, &fp.ext);
        }
    }
    if fp.toks.is_sparse() {
        w.add_owned(P_TOKS_COMPACT, fp.toks.words());
    } else if fp.toks.len() > 256 {
        let compact = crate::compact_toks::encode_compact(&fp.toks, a, fp.tok_base, None, None, None);
        if compact.len() < fp.toks.words().len() {
            w.add_owned(P_TOKS_COMPACT, &compact);
        } else {
            w.add(P_TOKS, fp.toks.words());
        }
    } else {
        w.add(P_TOKS, fp.toks.words());
    }
    w.add(P_EXP_MAP, fp.exp_map.bytes());
    w.add(P_TOK_ORIGIN, fp.tok_origin.bytes());
    w.add_owned(P_BODIES, &bodies);
    w.add_owned(P_BASE, &a.bases());
    // the part's sources continue its file's numbers (restore_origins: a certified part adopts them)
    let mut local = LocalSources::default();
    local.number(&pf.token_origins);
    local.number(&fp.token_origins);
    local.add_origins(&mut w, P_TOKEN_ORIGINS, &fp.token_origins);
    w.add_chunks(P_SOURCES, source_chunks(pf, &local, &fp.token_origins));
    let mut k = 0u32;
    macro_rules! put {
        ($($loc:ident $f:ident: $t:ident),*) => {
            $( w.add(P_AST + k, ast_slice!($loc, a, $f)); k += 1; )*
        };
    }
    ast_arrays!(put);
    let _ = k;
    // its macro_rules expansions (hygiene), after the tree
    w.add(P_RULES_EXP, fp.rules_exp.bytes());
    w.add(P_BODY_ORIGIN, fp.body_origin.bytes());
    w.add(P_PM_EDITIONS, fp.pm_editions.bytes());
    // the gated syntax in its bodies, which a check and a run's app check report (E0658)
    w.add_owned(P_GATED, &gated_words(a));
    Some(w)
}

/// `Ast::gated_syntax` as (index in `GATED_SYNTAX`, position) pairs (S_GATED, P_GATED).
fn gated_words(a: &crate::ast::Ast) -> Vec<u32> {
    a.gated_syntax().iter().flat_map(|&(f, pos)| {
        let i = crate::ast::GATED_SYNTAX.iter().position(|g| *g == f).expect("a gated syntax feature of GATED_SYNTAX");
        [i as u32, pos]
    }).collect()
}

/// A part read from its image, continuing a file whose arrays end at `ends` (AST ids) and
/// `src`/`toks`/`rules` (positions); `sources`: the file's registry (restore_origins).
fn part_from_image(path: &str, ends: [u32; crate::ast::ARENAS], (src, toks, rules): (usize, usize, usize), img: &'static [u8], sources: &mut Option<std::sync::Arc<SourceRegistry>>, certified: bool) -> Option<(crate::parser::FilePart, crate::ast::Ast)> {
    use crate::ast::*;
    let Some(r) = Reader::new(img) else { return None };
    let (Some(ext), Some(ptoks), Some(em), Some(to), Some(bodies), Some(base), Some(origins), Some(srcs)) = (
        r.bytes(0, P_EXT).map(crate::parser::PartText::mapped).or_else(||
            crate::parser::PartText::framed(r.bytes(0, P_EXT_LZ4)?, (u32::MAX as usize).checked_sub(src)?)),
        read_toks_section(&r, 1, P_TOKS, P_TOKS_COMPACT, None, None, certified),
        r.slice::<u8>(2, P_EXP_MAP).and_then(Table::<Regions>::mapped),
        r.slice::<u8>(3, P_TOK_ORIGIN).and_then(Table::<Maps>::mapped),
        r.slice::<u32>(4, P_BODIES),
        r.slice::<u32>(5, P_BASE),
        r.slice::<u8>(6, P_TOKEN_ORIGINS),
        r.slice::<u8>(7, P_SOURCES),
    ) else {
        mismatch(path, "part.sections");
        return None;
    };
    let Some(origins) = restore_origins(origins, srcs, sources, certified) else { mismatch(path, "part.sources"); return None; };
    // the part continues the file's ids and positions: its base must be the file's ends
    if base != &ends[..] { mismatch(path, "part.base"); return None; }
    if bodies.len() % 6 != 0 { mismatch(path, "part.bodies"); return None; }
    let mut a = Ast::default();
    a.set_base(ends);
    let mut k = 0usize;
    macro_rules! get {
        ($($loc:ident $f:ident: $t:ident),*) => {
            $( match r.slice::<$t>(8 + k, P_AST + k as u32) { Some(x) => map_array!($loc, a, $f, x), None => { mismatch(path, concat!("part.ast.", stringify!($f))); return None; } } k += 1; )*
        };
    }
    ast_arrays!(get);
    let (Some(rules_exp), Some(body_origin), Some(pm_editions)) = (r.slice::<u8>(8 + k, P_RULES_EXP).and_then(Table::<Rules>::mapped), r.slice::<u8>(9 + k, P_BODY_ORIGIN).and_then(Table::<Maps>::mapped),
        r.slice::<u8>(10 + k, P_PM_EDITIONS).and_then(Table::<Regions>::mapped)) else {
        mismatch(path, "part.rules");
        return None;
    };
    let Some(gated) = r.slice::<u32>(11 + k, P_GATED).and_then(GatedSyntax::decode) else { mismatch(path, "part.gated"); return None; };
    if !gated.is_empty() { a.cold_mut().gated_syntax = gated.into(); }
    let fp = crate::parser::FilePart {
        src_base: src as u32, tok_base: toks as u32, rules_base: rules as u32,
        rules_exp, body_origin, pm_editions, next: Default::default(),
        ext,
        toks: ptoks,
        exp_map: em,
        tok_origin: to,
        token_origins: origins,
        bodies: crate::parser::PartBodies::Mapped(bodies),
        image: None,
    };
    Some((fp, a))
}

/// Whether part `a` (with its AST `aa`) holds the same parse as `b` (`ba`): every array's
/// length, and verifying, every array's contents.
fn same_part(a: &crate::parser::FilePart, aa: &crate::ast::Ast, b: &crate::parser::FilePart, ba: &crate::ast::Ast) -> bool {
    let v = verify();
    let mut s = aa.bases() == ba.bases() && aa.gated_syntax() == ba.gated_syntax() && a.bodies.iter().eq(b.bodies.iter()) && a.ext.len() == b.ext.len() && a.toks.len() == b.toks.len()
        && a.exp_map.len() == b.exp_map.len() && a.tok_origin.len() == b.tok_origin.len() && a.token_origins.len() == b.token_origins.len()
        && a.rules_exp.len() == b.rules_exp.len() && a.body_origin.len() == b.body_origin.len() && a.pm_editions.len() == b.pm_editions.len();
    if v {
        s = s && a.ext[..] == b.ext[..] && a.toks.same_tokens(&b.toks) && a.exp_map == b.exp_map && a.tok_origin == b.tok_origin && a.token_origins == b.token_origins
            && a.rules_exp == b.rules_exp && a.body_origin == b.body_origin && a.pm_editions == b.pm_editions;
    }
    macro_rules! cmp {
        ($($loc:ident $f:ident: $t:ident),*) => {
            $({
                let (left, right) = (ast_slice!($loc, aa, $f), ast_slice!($loc, ba, $f));
                s = s && left.len() == right.len() && (!v || format!("{left:?}") == format!("{right:?}"));
            };)*
        };
    }
    ast_arrays!(cmp);
    s
}

/// A part this run parsed, before its publication (ParsedFile::part): its arrays become slices
/// of its image when the image holds the same parse.
pub fn map_part(path: &str, pf: &ParsedFile, fp: &mut crate::parser::FilePart, a: &mut crate::ast::Ast, img: &'static [u8]) -> bool {
    let mut sources = pf.sources.clone();
    let Some((mut mfp, ma)) = part_from_image(path, a.bases(), (fp.src_base as usize, fp.tok_base as usize, fp.rules_base as usize), img, &mut sources, false) else { return false };
    // the part's source registry is its file's: an image must not need another one
    let same_registry = match (&sources, &*pf.sources) {
        (Some(x), Some(y)) => std::sync::Arc::ptr_eq(x, y),
        (None, None) => true,
        _ => false,
    };
    if !same_registry || !same_part(&mfp, &ma, fp, a) {
        return mismatch(path, "part.verify");
    }
    // A cold parse already owns the expansion text. Keep it until this file retires.
    if mfp.ext.frame().is_some() { std::mem::swap(&mut mfp.ext, &mut fp.ext); }
    *fp = mfp;
    *a = ma;
    PARTS_MAPPED.fetch_add(1, Ordering::Relaxed);
    true
}

/// Decode privately. A deferred segment must continue this exact tree, cover
/// every skipped item in source order, and use the file's existing registry.
pub(crate) fn deferred_part(path: &str, pf: &ParsedFile, img: &'static [u8]) -> Option<(crate::parser::FilePart, crate::ast::Ast)> {
    if pf.ast.part.get().is_some() { return None; }
    let mut sources = pf.sources.clone();
    let base = (pf.src.len(), pf.toks.len(), pf.rules_exp.len());
    let ends = pf.ast.ends();
    let (fp, ast) = part_from_image(path, ends, base, img, &mut sources, true)?;
    if sources.is_some() != pf.sources.is_some() || !part_qualifies(&fp, &ast) { return None; }
    let mut rows = fp.bodies.iter();
    let (mut expr, mut pat) = (ends[0], ends[1]);
    for (i, it) in pf.ast.items.iter().enumerate() {
        let crate::ast::ItemKind::Fn(sig, body, _) = it.kind else { continue };
        if body.is_some() || pf.ast.fn_sig(sig).lazy_body.is_none() { continue; }
        let (item, result) = rows.next()?;
        let (block, [e0, e1, p0, p1]) = result.ok()?;
        if item as usize != i || !ast.has_block(block) || (e0, p0) != (expr, pat) || e1 < e0 || p1 < p0 { return None; }
        (expr, pat) = (e1, p1);
    }
    let end = ast.ends();
    if rows.next().is_some() || (expr, pat) != (end[0], end[1]) { return None; }
    drop(rows);
    Some((fp, ast))
}

/// Warm restore before anything asked for bodies. Verify mode compares a fresh parse.
/// `certified`: the image belongs to a certified collected graph (restore_origins).
pub fn apply_part(path: &str, pf: &mut ParsedFile, img: &'static [u8], cfg: &crate::cfg::CfgSet, certified: bool) -> bool {
    if pf.part.get().is_some() || pf.ast.part.get().is_some() || pf.lazy.is_none() { return false; }
    let base = (pf.src.len(), pf.toks.len(), pf.rules_exp.len());
    let ends = pf.ast.ends();
    let mut sources = pf.sources.take();
    let got = part_from_image(path, ends, base, img, &mut sources, certified);
    *pf.sources = sources;
    let Some((fp, a)) = got else { return false };
    if verify() {
        // Verify reparses as a warm run would.
        let (fresh, fresh_ast) = crate::parser::parse_part(pf, cfg);
        if !same_part(&fp, &a, &fresh, &fresh_ast) {
            return mismatch(path, "part.verify");
        }
    }
    let _ = pf.ast.part.set(Box::new(a));
    let _ = pf.part.set(Box::new(fp));
    PARTS_MAPPED.fetch_add(1, Ordering::Relaxed);
    true
}

/// An image's own numbers for the other files its token origins come from: 1, 2, ... in the
/// order the origins first name them. The run's registry hands its ids out in arrival order
/// (SourceRegistry::source_id, from parse workers), so an image written with those would differ
/// from run to run for the same parse; with these, the same parse gives the same bytes.
#[derive(Default)]
struct LocalSources {
    of: std::collections::HashMap<u32, u32>,
    /// whether every number is the run's id already (nothing to rewrite)
    renumbered: bool,
}

impl LocalSources {
    /// Numbers the files `origins` names that have none yet, after those that have.
    fn number(&mut self, origins: &Table<Origins>) {
        for o in origins.iter() {
            let id = o.source.file;
            if id == 0 || self.of.contains_key(&id) { continue; }
            let n = self.of.len() as u32 + 1;
            self.renumbered |= n != id;
            self.of.insert(id, n);
        }
    }

    /// `origins` as section `sec`, with these numbers.
    fn add_origins<'a>(&self, w: &mut Writer<'a>, sec: u32, origins: &'a Table<Origins>) {
        if self.renumbered { w.add_owned(sec, origins.remap_files(|id| self.of[&id]).bytes()); } else { w.add(sec, origins.bytes()); }
    }
}

/// Store source identities and immutable snapshots next to the arena, under the image's own
/// numbers (LocalSources); restore never treats them as IDs in another load.
fn source_chunks(pf: &ParsedFile, local: &LocalSources, origins: &Table<Origins>) -> Vec<crate::image::Chunk<'static>> {
    use crate::image::Chunk;
    use crate::crate_image::Codec;
    let mut ids: Vec<(u32, u32)> = origins.iter().map(|o| o.source.file).filter(|id| *id != 0).map(|id| (local.of[&id], id)).collect();
    ids.sort_unstable();
    ids.dedup();
    let mut head = Vec::new();
    ids.len().put(&mut head);
    let mut chunks = vec![Chunk::Owned(head)];
    for (n, id) in ids {
        let src = pf.sources.as_ref().expect("origin source registry").get(id).expect("origin source snapshot");
        let mut head = Vec::new();
        n.put(&mut head);
        src.path.put(&mut head);
        src.src.len().put(&mut head);
        chunks.push(Chunk::Owned(head));
        chunks.push(match &src.src {
            crate::source::SourceBytes::Shared(bytes) => Chunk::Shared(bytes.clone()),
            crate::source::SourceBytes::SharedPrefix(bytes, len) => Chunk::Owned(bytes[..(*len).min(bytes.len())].to_vec()),
            crate::source::SourceBytes::Mapped(bytes) => Chunk::Mapped(bytes),
        });
    }
    chunks
}

fn source_snapshots(bytes: &'static [u8]) -> Option<Vec<(u32, String, &'static [u8])>> {
    use crate::crate_image::{Codec, Decode};
    let mut r = Decode::new(bytes);
    let count = usize::get(&mut r)?;
    if count > r.bytes.len() { return None; }
    let mut snapshots = Vec::with_capacity(count);
    for _ in 0..count {
        let old = u32::get(&mut r)?;
        let path = String::get(&mut r)?;
        let len = usize::get(&mut r)?;
        snapshots.push((old, path, r.take(len)?));
    }
    if !r.bytes.is_empty() { return None; }
    Some(snapshots)
}

fn restore_origins(origins: &'static [u8], bytes: &'static [u8], sources: &mut Option<std::sync::Arc<SourceRegistry>>, certified: bool) -> Option<Table<Origins>> {
    let origins = Table::<Origins>::mapped(origins)?;
    let snapshots = source_snapshots(bytes)?;
    if certified {
        // The completed collected graph references this exact immutable file image.
        // Its origin array is trusted like the AST arrays, under the store checksum;
        // preserving source IDs makes a full origin scan/remap unnecessary at boot.
        match sources {
            None => {
                if !snapshots.is_empty() { *sources = Some(std::sync::Arc::new(SourceRegistry::from_mapped(snapshots)?)); }
                return Some(origins);
            }
            // a lazily parsed part continues its file's registry: same IDs, nothing to remap
            Some(reg) if snapshots.iter().all(|(old, path, src)| reg.adopt_mapped(*old, path, src)) => return Some(origins),
            Some(_) => {}
        }
    }
    let mut ids = std::collections::HashMap::new();
    for (old, path, src) in snapshots {
        if old == 0 || ids.contains_key(&old) { return None; }
        let len = u32::try_from(src.len()).ok()?;
        let id = sources.get_or_insert_with(Default::default).register_mapped(&path, src).ok()?;
        ids.insert(old, (id, len));
    }
    let mut same = true;
    let mut end = 0;
    for o in origins.iter() {
        if o.lo < end || o.hi < o.lo || o.source.hi < o.source.lo { return None; }
        end = o.hi;
        if o.source.file != 0 {
            let &(id, len) = ids.get(&o.source.file)?;
            if o.source.hi > len { return None; }
            same &= id == o.source.file;
        }
    }
    if same { return Some(origins); }
    Some(origins.remap_files(|f| ids[&f].0))
}

fn same_origins(a: &ParsedFile, ao: &Table<Origins>, b: &ParsedFile, bo: &Table<Origins>) -> bool {
    ao.len() == bo.len() && ao.iter().zip(bo.iter()).all(|(x, y)| {
        if (x.lo, x.hi, x.source.lo, x.source.hi) != (y.lo, y.hi, y.source.lo, y.source.hi) { return false; }
        match (x.source.file, y.source.file) {
            (0, 0) => true,
            (0, _) | (_, 0) => false,
            (xi, yi) => {
                let xs = a.sources.as_ref().and_then(|s| s.get(xi).ok());
                let ys = b.sources.as_ref().and_then(|s| s.get(yi).ok());
                xs.zip(ys).is_some_and(|(x, y)| x.path == y.path && *x.src == *y.src)
            }
        }
    })
}

/// The run summary line.
pub fn summary() -> Option<String> {
    let (m, r) = (MAPPED_FILES.load(Ordering::Relaxed), RECORDED_FILES.load(Ordering::Relaxed));
    let bad = MISMATCHED.load(Ordering::Relaxed);
    let worker = crate::preload::WORKER_IMAGES.load(Ordering::Relaxed);
    let deferred = PARTS_DEFERRED.load(Ordering::Relaxed);
    if m + r + bad + deferred == 0 {
        return None;
    }
    let mut line = format!(
        "relax front: {} parts (lazily parsed bodies) mapped, {} recorded; {} files mapped from images ({:.1} MB of heap released), {} recorded ({:.1} MB; {} by parse workers, {} of them for parses the load made again or did not take, {:.1} MB), {} images not matching the parse, {} mapped arrays copied back by a change ({:.1} MB); {} files of parsed crates taken from earlier images",
        PARTS_MAPPED.load(Ordering::Relaxed),
        PARTS_RECORDED.load(Ordering::Relaxed),
        m,
        MAPPED_BYTES.load(Ordering::Relaxed) as f64 / 1e6,
        r,
        RECORDED_BYTES.load(Ordering::Relaxed) as f64 / 1e6,
        worker,
        worker - crate::preload::WORKER_IMAGES_USED.load(Ordering::Relaxed).min(worker),
        (crate::preload::WORKER_IMAGE_BYTES.load(Ordering::Relaxed).saturating_sub(crate::preload::WORKER_IMAGE_BYTES_USED.load(Ordering::Relaxed))) as f64 / 1e6,
        bad,
        crate::arena::COPIES.load(Ordering::Relaxed),
        crate::arena::COPIED_BYTES.load(Ordering::Relaxed) as f64 / 1e6,
        crate::preload::PREVIOUS_FILES.load(Ordering::Relaxed)
    );
    if deferred != 0 {
        line.push_str(&format!(", {deferred} deferred parts, {} demanded, {} source fallbacks",
            PART_DEMANDS.load(Ordering::Relaxed), PART_FALLBACKS.load(Ordering::Relaxed)));
    }
    Some(line)
}

macro_rules! count_ast_arrays {
    ($($loc:ident $field:ident: $ty:ident),*) => { [$(stringify!($field)),*].len() };
}
const MAIN_SECTIONS: usize = 8 + ast_arrays!(count_ast_arrays) + 5;

/// Main-file sections are written consecutively with eight-byte alignment. Keeping
/// their byte lengths and the first offset represents every range in one word per
/// section. Recording verifies that layout against the real image, including empty
/// sections. A noncanonical layout remains readable through the certified reader.
#[repr(C)]
#[derive(Copy, Clone)]
pub(crate) struct FileDir {
    lengths: [u32; MAIN_SECTIONS],
    first: u32,
    numbering: [u8; 16],
    total_src: u32,
    required_src: u32,
    disk_tail: u32,
    tokens: u32,
    sources: u32,
    valid: u8,
    source: u8,
    compact: u8,
    skeleton: u8,
}
// Every field is an integer or byte array. No implicit padding may enter the cache.
const _: () = assert!(size_of::<FileDir>() == 4 * (MAIN_SECTIONS + 11));
unsafe impl crate::image::Pod for FileDir {}

impl FileDir {
    pub(crate) fn fallback() -> Self {
        Self { lengths: [0; MAIN_SECTIONS], first: 0, numbering: [0; 16], total_src: 0,
            required_src: u32::MAX, disk_tail: 0, tokens: 0, sources: 0,
            valid: 0, source: 0, compact: 0, skeleton: 0 }
    }

    pub(crate) fn is_valid(&self) -> bool { self.valid == 1 }

    pub(crate) fn accepts_src_len(&self, len: u32) -> bool {
        len <= self.total_src && (self.required_src == u32::MAX || self.required_src == len)
    }
}

fn next_section(end: usize) -> Option<usize> { Some(end.checked_add(7)? & !7) }

/// Check the exact image once, while recording the collected graph. The compact
/// token reader checks its inner packed headers, retained runs and expansion frame.
pub(crate) fn extract_file_dir(path: &str, hash: u128, img: &'static [u8]) -> Option<FileDir> {
    use crate::ast::*;
    let r = Reader::new(img)?;
    if r.len() != MAIN_SECTIONS { return None; }
    let mut dir = FileDir::fallback();
    let mut next = None;
    let mut lengths = dir.lengths.iter_mut();
    let mut record = |ptr: *const u8, len: usize| -> Option<()> {
        let off = (ptr as usize).checked_sub(img.as_ptr() as usize)?;
        if let Some(expected) = next {
            if off != expected { return None; }
        } else {
            dir.first = off.try_into().ok()?;
        }
        *lengths.next()? = len.try_into().ok()?;
        next = Some(next_section(off.checked_add(len)?)?);
        Some(())
    };
    macro_rules! section {
        ($slice:expr) => {{
            let s = $slice;
            record(s.as_ptr().cast(), std::mem::size_of_val(s))?;
            s
        }};
    }
    if let Some(raw) = r.bytes(0, S_SRC) {
        dir.total_src = section!(raw).len().try_into().ok()?;
    } else if let Some(frame) = r.bytes(0, S_SRC_LZ4) {
        dir.source = 1;
        dir.total_src = crate::lz4::framed_len(section!(frame), u32::MAX as usize)?.try_into().ok()?;
    } else {
        let rec = section!(r.bytes(0, S_SRC_DISK)?);
        let (disk, identity, authored, ext, lz4, tail) = decode_disk_src(rec)?;
        if disk != path || identity != hash || lz4 && crate::lz4::framed_len(tail, ext as usize)? != ext as usize { return None; }
        dir.source = if lz4 { 3 } else { 2 };
        dir.required_src = authored;
        dir.total_src = authored.checked_add(ext)?;
        dir.disk_tail = (rec.len() - tail.len()).try_into().ok()?;
    }
    let toks = if let Some(words) = r.slice::<u32>(1, S_TOKS) {
        PackedToks::mapped(section!(words))?
    } else {
        dir.compact = 1;
        let words = section!(r.slice::<u32>(1, S_TOKS_COMPACT)?);
        // No token query happens here. The provider only needs a source handle.
        let toks = crate::compact_toks::mapped_compact(words, Some(FileSrc::mapped(&[])), None, true)?;
        if words[1] != 0 {
            if words[3] > dir.total_src || (dir.required_src != u32::MAX && dir.required_src != words[3]) { return None; }
            dir.required_src = words[3];
        }
        toks
    };
    dir.tokens = toks.len().try_into().ok()?;
    Table::<Regions>::mapped(section!(r.bytes(2, S_EXP_MAP)?))?;
    Table::<Maps>::mapped(section!(r.bytes(3, S_TOK_ORIGIN)?))?;
    Table::<Rules>::mapped(section!(r.bytes(4, S_RULES_EXP)?))?;
    Table::<Maps>::mapped(section!(r.bytes(5, S_BODY_ORIGIN)?))?;
    Table::<Origins>::mapped(section!(r.bytes(6, S_TOKEN_ORIGINS)?))?;
    let snapshots = source_snapshots(section!(r.bytes(7, S_SOURCES)?))?;
    dir.sources = snapshots.len().try_into().ok()?;
    if !snapshots.is_empty() { SourceRegistry::from_mapped(snapshots)?; }
    let mut k = 8;
    macro_rules! arrays {
        ($($loc:ident $f:ident: $t:ident),*) => { $(
            section!(r.slice::<$t>(k, S_AST + (k - 8) as u32)?);
            k += 1;
        )* };
    }
    ast_arrays!(arrays);
    GatedSyntax::decode(section!(r.slice::<u32>(k, S_GATED)?))?;
    Table::<Regions>::mapped(section!(r.bytes(k + 1, S_PM_EDITIONS)?))?;
    let &[lo, hi] = section!(r.slice::<u64>(k + 2, S_NUMBERING)?) else { return None };
    dir.numbering = (u128::from(lo) | (u128::from(hi) << 64)).to_le_bytes();
    Table::<Maps>::mapped(section!(r.bytes(k + 3, S_META_ORIGIN)?))?;
    let flags = section!(r.slice::<u32>(k + 4, S_LAZY_FLAGS)?);
    dir.skeleton = read_lazy_flags(flags)?.0.into();
    if next != Some(img.len()) { return None; }
    dir.valid = 1;
    Some(dir)
}

/// Range construction only. All header reads belong in the record path above.
struct DirSections<'a> {
    img: &'static [u8],
    offset: usize,
    lengths: std::slice::Iter<'a, u32>,
}

impl DirSections<'_> {
    fn take<T: crate::image::Pod>(&mut self) -> Option<&'static [T]> {
        let len = *self.lengths.next()? as usize;
        let end = self.offset.checked_add(len)?;
        let bytes = self.img.get(self.offset..end)?;
        self.offset = next_section(end)?;
        let ptr = bytes.as_ptr().cast::<T>();
        if !ptr.is_aligned() || len % size_of::<T>() != 0 { return None; }
        // The aligned, bounded section was recorded with this element type by
        // Reader::slice. Like the original reader, the store pins it for life.
        Some(unsafe { std::slice::from_raw_parts(ptr, len / size_of::<T>()) })
    }
}

/// Restore a certified main file without loading any byte from its pinned image.
pub(crate) fn restore_from_dir(meta: &mut crate::crate_image::FileMeta, img: &'static [u8],
    dir: &FileDir, roots: &[std::path::PathBuf]) -> Option<ParsedFile> {
    use crate::ast::*;
    if !dir.is_valid() || dir.numbering != meta.numbering.to_le_bytes() || !dir.accepts_src_len(meta.src_len) { return None; }
    let mut sections = DirSections { img, offset: dir.first as usize, lengths: dir.lengths.iter() };
    let bytes = sections.take::<u8>()?;
    let authored = meta.src_len as usize;
    let src = match dir.source {
        0 if bytes.len() == dir.total_src as usize => FileSrc::mapped(bytes),
        1 => FileSrc::lz4(bytes, authored, dir.total_src as usize, None),
        2 | 3 => {
            let path = std::path::Path::new(&meta.path);
            if !crate::unit_cache::under_trusted_roots(path, roots)
                && !std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() == authored as u64) { return None; }
            let tail = bytes.get(dir.disk_tail as usize..)?;
            let ext = dir.total_src as usize - authored;
            if dir.source == 2 && tail.len() != ext { return None; }
            FileSrc::disk(&meta.path, meta.hash, authored, ext, dir.source == 3, tail, None)
        }
        _ => return None,
    };
    let tok_words = sections.take::<u32>()?;
    let packed = if dir.compact == 1 {
        crate::compact_toks::mapped_compact(tok_words, Some(src.clone()), Some(meta.src_len), false)?
    } else {
        crate::packed::PackedToks::mapped(tok_words)?
    };
    if packed.len() != dir.tokens as usize { return None; }
    let toks = crate::compact_toks::FileToks::from(packed);
    let exp_map = Table::mapped(sections.take()?)?;
    let tok_origin = Table::mapped(sections.take()?)?;
    let rules_exp = Table::mapped(sections.take()?)?;
    let body_origin = Table::mapped(sections.take()?)?;
    let token_origins = Table::mapped(sections.take()?)?;
    let snapshots = sections.take::<u8>()?;
    let mut registry = if dir.sources == 0 {
        None
    } else {
        let rows = source_snapshots(snapshots)?;
        if rows.is_empty() { None } else { Some(std::sync::Arc::new(SourceRegistry::from_mapped(rows)?)) }
    };
    if meta.token_input {
        register_token_source(&mut registry, &src, &meta.path, authored)?;
    }
    let sources = FileSources::Ready(registry);
    let mut ast = Ast::default();
    macro_rules! arrays {
        ($($loc:ident $f:ident: $t:ident),*) => { $(map_array!($loc, ast, $f, sections.take::<$t>()?);)* };
    }
    ast_arrays!(arrays);
    let gates = sections.take::<u32>()?;
    if !gates.is_empty() { ast.cold_mut().gated_syntax = GatedSyntax::mapped_from_dir(gates)?; }
    let pm_editions = Table::mapped(sections.take()?)?;
    if sections.take::<u64>()?.len() != 2 { return None; }
    let meta_origin = Table::mapped(sections.take()?)?;
    let pairs = sections.take::<u32>()?.get(1..)?;
    if pairs.len() % 2 != 0
        || pairs.chunks_exact(2).any(|p| u16::try_from(p[1]).is_err())
        || sections.offset != img.len()
        || dir.skeleton > 1
        || dir.compact > 1
    {
        return None;
    }
    Some(ParsedFile {
        src, toks, ast, exp_map, tok_origin, rules_exp, body_origin, token_origins, sources, pm_editions, meta_origin,
        edition: meta.edition, src_len: meta.src_len, token_input: meta.token_input,
        source_hash: std::sync::OnceLock::from((meta.path.clone(), meta.hash)),
        numbering: std::sync::OnceLock::from(meta.numbering), lazy: meta.lazy.take(),
        skeleton_lex: dir.skeleton == 1, lazy_flags: LazyFlags::Mapped(pairs),
        authored_n: 0, authored_patches: Default::default(), line_starts: Default::default(),
        part: Default::default(), impl_heads: Default::default(), image: None, sink: None, line_origins: Default::default(),
    })
}

fn register_token_source(sources: &mut Option<std::sync::Arc<SourceRegistry>>, src: &FileSrc, path: &str, len: usize) -> Option<()> {
    let registry = sources.get_or_insert_with(Default::default);
    match src.to_source_bytes(len) {
        Some(bytes) => registry.register_bytes(path, bytes).ok()?,
        None => registry.register(path, src.with_authored(len, |b| std::sync::Arc::<[u8]>::from(b))).ok()?,
    };
    Some(())
}

/// Construct arrays directly from a validated store; no temporary source/token/AST heap.
/// The caller pins the store before passing its process-lifetime slices here.
pub fn restore(meta: &mut crate::crate_image::FileMeta, img: &'static [u8]) -> Option<ParsedFile> {
    restore_inner(meta, img, false, &[])
}

/// The collected graph's single input certificate already verified this source hash and
/// selected this exact file-image key. Keep section/bounds and asynchronous checksum checks;
/// preserve source identities so authored origins can remain mapped without a boot-time scan.
pub fn restore_certified(meta: &mut crate::crate_image::FileMeta, img: &'static [u8]) -> Option<ParsedFile> {
    restore_certified_with_tree(meta, img, &[])
}

pub(crate) fn restore_certified_with_tree(meta: &mut crate::crate_image::FileMeta, img: &'static [u8],
                                          roots: &[std::path::PathBuf]) -> Option<ParsedFile> {
    restore_inner(meta, img, true, roots)
}

fn restore_inner(meta: &mut crate::crate_image::FileMeta, img: &'static [u8], certified: bool, roots: &[std::path::PathBuf]) -> Option<ParsedFile> {
    // A provider owns live lowering state; current image formats cannot reconstruct it.
    use crate::ast::*;
    let r = Reader::new(img)?;
    let src = if let Some(raw) = r.slice::<u8>(0, S_SRC) {
        if meta.src_len as usize > raw.len()
            || (!certified && crate::crate_image::file_hash(&meta.path, &raw[..meta.src_len as usize]) != meta.hash)
        {
            return None;
        }
        FileSrc::mapped(raw)
    } else if let Some(frame) = r.bytes(0, S_SRC_LZ4) {
        let total_len = if certified {
            crate::lz4::framed_len(frame, u32::MAX as usize)?
        } else {
            crate::lz4::validated_len(frame, u32::MAX as usize)?
        };
        if meta.src_len as usize > total_len {
            return None;
        }
        if !certified {
            let prefix = crate::lz4::decompress_framed_prefix(frame, meta.src_len as usize)?;
            if crate::crate_image::file_hash(&meta.path, &prefix) != meta.hash {
                return None;
            }
        }
        FileSrc::lz4(frame, meta.src_len as usize, total_len, None)
    } else if let Some(rec) = r.bytes(0, S_SRC_DISK) {
        let (dpath, dhash, dsrc_len, dext_len, dext_lz4, dext_bytes) = decode_disk_src(rec)?;
        if dsrc_len != meta.src_len || dhash != meta.hash {
            return None;
        }
        if dext_lz4 {
            let got_ext = if certified {
                crate::lz4::framed_len(dext_bytes, dext_len as usize)?
            } else {
                crate::lz4::validated_len(dext_bytes, dext_len as usize)?
            };
            if got_ext != dext_len as usize {
                return None;
            }
        }
        if !certified {
            // Verify on-disk immutable source exists and still matches the recorded hash;
            // any deletion or modification cleanly misses and falls back to reparse.
            let disk = std::fs::read(dpath).ok()?;
            if disk.len() != dsrc_len as usize || crate::crate_image::file_hash(dpath, &disk) != meta.hash {
                return None;
            }
        } else if !crate::unit_cache::under_trusted_roots(std::path::Path::new(dpath), roots) {
            // Outside the certified tree, refuse if the disk file is gone or its size no longer matches.
            if !std::fs::metadata(dpath).is_ok_and(|m| m.is_file() && m.len() == dsrc_len as u64) {
                return None;
            }
        }
        FileSrc::disk(dpath, dhash, dsrc_len as usize, dext_len as usize, dext_lz4, dext_bytes, None)
    } else {
        return None;
    };
    let mut ast = Ast::default();
    let mut k = 0usize;
    macro_rules! get { ($($loc:ident $f:ident: $t:ident),*) => { $(map_array!($loc, ast, $f, r.slice::<$t>(8 + k, S_AST + k as u32)?); k += 1;)* }; }
    ast_arrays!(get);
    // the gated syntax, which `makepad check` reports (E0658) from the restored tree too
    let gated = GatedSyntax::decode(r.slice::<u32>(8 + k, S_GATED)?)?;
    if !gated.is_empty() { ast.cold_mut().gated_syntax = gated.into(); }
    let mut sources = None;
    let origins = restore_origins(r.slice(6, S_TOKEN_ORIGINS)?, r.slice(7, S_SOURCES)?, &mut sources, certified)?;
    if meta.token_input {
        register_token_source(&mut sources, &src, &meta.path, meta.src_len as usize)?;
    }
    // the record (its file metadata: lazy bodies, prepared blocks; a collected program's ids)
    // was made over one parse of the file: an image of another parse of the same text is not it
    let numbering = match r.slice::<u64>(10 + k, S_NUMBERING)? {
        &[lo, hi] => lo as u128 | (hi as u128) << 64,
        _ => return None,
    };
    if numbering != meta.numbering {
        mismatch(&meta.path, "numbering");
        return None;
    }
    let toks = read_toks_section(&r, 1, S_TOKS, S_TOKS_COMPACT, Some(src.clone()), Some(meta.src_len), certified)?;
    let (skeleton_lex, lazy_flags) = read_lazy_flags(r.slice::<u32>(12 + k, S_LAZY_FLAGS)?)?;
    Some(ParsedFile {
        authored_n: 0, authored_patches: Box::default(),
        src,
        toks: toks.into(),
        ast,
        edition: meta.edition,
        src_len: meta.src_len,
        source_hash: std::sync::OnceLock::from((meta.path.clone(), meta.hash)),
        numbering: std::sync::OnceLock::from(numbering),
        token_input: meta.token_input,
        sources: FileSources::Ready(sources),
        token_origins: origins,
        lazy: meta.lazy.take(),
        exp_map: Table::mapped(r.slice(2, S_EXP_MAP)?)?,
        tok_origin: Table::mapped(r.slice(3, S_TOK_ORIGIN)?)?,
        rules_exp: Table::mapped(r.slice(4, S_RULES_EXP)?)?,
        body_origin: Table::mapped(r.slice(5, S_BODY_ORIGIN)?)?,
        meta_origin: Table::mapped(r.slice(11 + k, S_META_ORIGIN)?)?,
        pm_editions: Table::mapped(r.slice(9 + k, S_PM_EDITIONS)?)?,
        line_starts: Default::default(),
        part: Default::default(),
        impl_heads: Default::default(),
        image: None,
        sink: None,
        line_origins: Default::default(),
        skeleton_lex,
        lazy_flags,
    })
}

fn verify_ast(a: &crate::ast::Ast, b: &crate::ast::Ast) {
    assert_eq!(a.bases(), b.bases(), "front AST base");
    assert_eq!(a.gated_syntax(), b.gated_syntax(), "front AST gated syntax");
    macro_rules! cmp { ($($loc:ident $f:ident: $t:ident),*) => { $(assert_eq!(format!("{:?}", ast_slice!($loc, a, $f)), format!("{:?}", ast_slice!($loc, b, $f)),"front AST {}",stringify!($f));)* }; }
    ast_arrays!(cmp);
}

pub fn verify_file(image: &ParsedFile, fresh: &ParsedFile) {
    verify_ast(&image.ast, &fresh.ast);
    assert_eq!(&image.src[..], &fresh.src[..], "front source");
    assert!(image.toks.same_tokens(&fresh.toks), "front tokens");
    assert_eq!(image.exp_map, fresh.exp_map);
    assert_eq!(image.tok_origin, fresh.tok_origin);
    assert!(same_origins(image, &image.token_origins, fresh, &fresh.token_origins), "front token origins");
    assert_eq!(image.rules_exp, fresh.rules_exp);
    assert_eq!(image.body_origin, fresh.body_origin);
    assert_eq!(image.meta_origin, fresh.meta_origin);
    assert_eq!(image.pm_editions, fresh.pm_editions);
    assert_eq!((image.edition, image.src_len, image.token_input), (fresh.edition, fresh.src_len, fresh.token_input));
    assert_eq!((image.skeleton_lex, &image.lazy_flags), (fresh.skeleton_lex, &fresh.lazy_flags), "front skeleton lex");
    assert_eq!(crate::crate_image::encode(&image.lazy), crate::crate_image::encode(&fresh.lazy));
    // Some callers compare main images before either side has demanded bodies.
    if let (Some(ip), Some(fp)) = (image.part.get(), fresh.part.get()) {
        let mut a = image.ast.part.get().expect("front part AST").as_ref();
        while let Some(next) = a.part.get() { a = next; }
        let mut b = fresh.ast.part.get().expect("front part AST").as_ref();
        while let Some(next) = b.part.get() { b = next; }
        verify_ast(a, b);
        assert_eq!((ip.src_base, ip.tok_base, ip.rules_base), (fp.src_base, fp.tok_base, fp.rules_base), "front part base");
        assert!(ip.bodies.iter().eq(fp.bodies.iter()), "front part bodies");
        assert_eq!(&ip.ext[..], &fp.ext[..], "front part source");
        assert!(ip.toks.same_tokens(&fp.toks), "front part tokens");
        assert_eq!(ip.exp_map, fp.exp_map);
        assert_eq!(ip.tok_origin, fp.tok_origin);
        assert!(same_origins(image, &ip.token_origins, fresh, &fp.token_origins), "front part token origins");
        assert_eq!(ip.rules_exp, fp.rules_exp);
        assert_eq!(ip.body_origin, fp.body_origin);
        assert_eq!(ip.pm_editions, fp.pm_editions);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIR_PATH: &str = "directory.rs";

    #[cfg(unix)]
    #[test]
    fn desktop_precompile_keeps_the_parsed_snapshot_across_edits() {
        isolated_test!(desktop_precompile_keeps_the_parsed_snapshot_across_edits);
        let dir = crate::run::desktop_pool_tests::Checkout::new();
        let path = dir.0.join("lib.rs");
        let text = b"#![no_std]\npub fn answer() -> u32 { 42 }";
        std::fs::write(&path, text).unwrap();
        let sess = std::sync::Arc::new(crate::Session::default());
        let load = || {
            let mut prog = crate::program::Program::new(&sess);
            prog.load_crate("fixture", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&sess, &[]), vec![]).unwrap();
            prog
        };
        let mut prog = load();
        let original = load();
        let held = prog.files[0].clone();
        spill_precompile_files(&mut prog, &dir.0).unwrap();
        assert!(!held.src.is_mapped());
        drop(held);
        spill_precompile_files(&mut prog, &dir.0).unwrap();
        std::fs::write(&path, b"changed").unwrap();
        crate::pack::release_scratch();
        let f = &prog.files[0];
        assert!(f.src.is_mapped() && f.toks.is_mapped() && f.ast.items.is_mapped());
        verify_file(f, &original.files[0]);
        let id = prog.sources.find(&prog.file_paths[0]).unwrap();
        assert_eq!(&*prog.sources.get(id).unwrap().src, text);
    }

    #[test]
    fn authored_digest_follows_source_replacement_and_excludes_expansion_text() {
        let hash = makepad_core_util::sha256::sha256;
        let mut src = FileSrc::from(b"abc".to_vec());
        assert_eq!(src.authored_sha256(3, hash), relax_base::sha256::sha256(b"abc"));
        src.extend_from_slice(b"expanded");
        assert_eq!(src.authored_sha256(3, |_| panic!("already hashed")), hash(b"abc"));
        assert_eq!(src.authored_sha256(2, hash), hash(b"ab"));
        assert!(src.take_owned_vec().is_some());
        src.extend_from_slice(b"def");
        assert_eq!(src.authored_sha256(3, hash), hash(b"def"));
        src = FileSrc::mapped(b"xyz");
        assert_eq!(src.authored_sha256(3, hash), hash(b"xyz"));
    }

    fn directory_fixture(large: bool) -> (ParsedFile, Vec<u8>, &'static [u8], FileDir) {
        let session = &std::sync::Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(session, &[]);
        let mut text = String::new();
        if large {
            text.push_str("pub struct Defaults { pub value: u32 = 7 }\n");
            text.push_str("macro_rules! mk { ($n:ident) => { pub fn $n() -> u32 { 3 } }; } mk!(extra);\n");
        }
        for i in 0..if large { 24 } else { 1 } {
            text.push_str(&format!("#[inline] pub fn f{i}(x: u32) -> u32 {{ let v = vec![x]; v[0] + {i} }}\n"));
        }
        let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("test", DIR_PATH, "test", &cfg));
        let scope = crate::macros::MacroScope::new(Default::default());
        let lexed = crate::lexer::lex_skeleton_soa(text.as_bytes(), 2021).unwrap();
        let (mut file, used) = crate::parser::parse_owned_ctx(session, text.into_bytes(), Some(lexed),
            2021, Some(scope), "test", Some(ctx), true).unwrap();
        let prep = crate::program::prepare_file(&mut file, &cfg);
        let meta = crate::crate_image::file_meta(DIR_PATH, "test", &file, &used.unwrap(), &prep, false);
        let img = image(encode(&file));
        let dir = extract_file_dir(DIR_PATH, file.source_hash(DIR_PATH), img).unwrap();
        assert_eq!((dir.source, dir.compact), if large { (1, 1) } else { (0, 0) });
        (file, meta, img, dir)
    }

    #[test]
    fn restore_dir_rejects_corrupt_sections() {
        for large in [false, true] {
            let (fresh, meta, img, dir) = directory_fixture(large);
            let gates = fresh.ast.gated_syntax().len();
            assert_eq!(gates, usize::from(large), "exercise both empty and nonempty gate sections");
            for fill in [0x00, 0xff, 0xa5] {
                let garbage = image(vec![fill; img.len()]);
                let mut meta = crate::crate_image::decode(&meta).unwrap();
                assert!(restore_from_dir(&mut meta, garbage, &dir, &[]).is_none(),
                    "corrupt image bytes must fail restore cleanly as a cache miss");
                assert!(meta.lazy.is_some(), "a refused restore preserves metadata for retry");
            }
            let mut meta = crate::crate_image::decode(&meta).unwrap();
            assert!(restore_from_dir(&mut meta, &img[..img.len() - 1], &dir, &[]).is_none());
            assert!(meta.lazy.is_some(), "a refused directory preserves metadata for retry");
        }
    }

    #[test]
    fn restore_dir_equals_restore_certified() {
        for large in [false, true] {
            let (fresh, bytes, img, dir) = directory_fixture(large);
            let mut meta = crate::crate_image::decode(&bytes).unwrap();
            let a = restore_certified(&mut meta, img).unwrap();
            let b = restore_from_dir(&mut crate::crate_image::decode(&bytes).unwrap(), img, &dir, &[]).unwrap();
            let materialized = a.src.is_materialized();
            assert_eq!(a.src.authored_sha256(a.src_len, makepad_core_util::sha256::sha256),
                relax_base::sha256::sha256(&fresh.src[..fresh.src_len as usize]));
            assert_eq!(a.src.is_materialized(), materialized);
            if large {
                let pos = fresh.src.iter().position(|&b| b == b'=').unwrap() as u32;
                assert_eq!(b.ast.gated_syntax(), &[("default_field_values", pos)]);
            }
            assert_eq!(b.ast.gated_syntax(), a.ast.gated_syntax());
            verify_file(&a, &b);
            assert_eq!(a.token_origins(), b.token_origins());
            assert_eq!(a.sources().is_some(), b.sources().is_some());
            assert_eq!(a.numbering(), b.numbering());
            assert_eq!(b.numbering(), fresh.numbering());
            assert_eq!(a.toks.to_vec(), b.toks.to_vec());
            for i in 0..a.toks.len() { assert_eq!(a.toks.attr_head_text(i), b.toks.attr_head_text(i)); }
        }
    }

    #[test]
    fn lazy_flags_rejects_corrupt_and_keeps_valid_mapped() {
        let (fresh, bytes, img, dir) = directory_fixture(true);
        assert!(fresh.skeleton_lex && !fresh.lazy_flags.is_empty());
        let flags = Reader::new(img).unwrap().slice::<u32>(MAIN_SECTIONS - 1, S_LAZY_FLAGS).unwrap();
        let offset = flags.as_ptr() as usize - img.as_ptr() as usize;
        let mut bad = img.to_vec();
        bad[offset + 8..offset + 12].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(restore_from_dir(&mut crate::crate_image::decode(&bytes).unwrap(), image(bad), &dir, &[]).is_none(),
            "corrupt lazy flags must fail restore cleanly as a cache miss");
        let restored = restore_from_dir(&mut crate::crate_image::decode(&bytes).unwrap(), img, &dir, &[]).unwrap();
        assert!(restored.lazy_flags().iter().eq(fresh.lazy_flags().iter()));
    }

    #[test]
    fn front_image_roundtrip_empty_cold_stays_none() {
        let session = std::sync::Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(&session, &[]);
        let path = "empty_cold.rs";
        for source in [&b""[..], b"fn minimal() {}"] {
            let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("test", path, "test", &cfg));
            let scope = crate::macros::MacroScope::new(Default::default());
            let (mut file, used) = crate::parser::parse_owned_ctx(&session, source.to_vec(), None,
                2021, Some(scope), "test", Some(ctx), false).unwrap();
            let prep = crate::program::prepare_file(&mut file, &cfg);
            assert!(file.ast.cold().is_none());
            let bytes = image(encode(&file));
            let metadata = crate::crate_image::file_meta(path, "test", &file, &used.unwrap(), &prep, false);
            let restored = restore(&mut crate::crate_image::decode(&metadata).unwrap(), bytes).unwrap();
            assert!(restored.ast.cold().is_none());
            assert_eq!(heap_bytes(&restored), 0);
            verify_file(&restored, &file);
            assert!(apply(path, &mut file, bytes));
            assert!(file.ast.cold().is_none());
            assert_eq!(heap_bytes(&file), 0);
        }

        let rich = r#"
            use crate::{S, Wrap};
            trait Bound { type Item; }
            trait Alias = Bound;
            impl Bound for S { type Item = u32; }
            union U { x: u32 }
            enum E { V }
            extern "C" { fn foreign(); }
            type Callback<'a, 'b: 'a, T> where T: Bound = fn(<T as Bound>::Item);
            mod m { pub(in crate::m) struct Visible; }
            struct S { x: u32 = 0 }
            struct Wrap(S);
            const VALUE: u32 = {
                #![allow(unused)]
                let Wrap(S { x }) = Wrap(S { x: 1 });
                let f = |n: u32| n;
                for n in values { while f(n) > 0 { n.method(); } }
                match x { _ => x };
                #[allow(unused)] x;
                asm!("", in(reg) x);
                let _: Path<Item = u8, Other: Copy>;
                let _: &dyn Fn(i32) -> u32;
                x
            };
            fn deferred(x: u32) -> u32 { x + 1 }
        "#;
        let rich = format!("{rich} use {}::Thing; const LONG: [u8; 1] = [{}1];",
            "x".repeat(256), " ".repeat(65535));
        let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("test", path, "test", &cfg));
        let scope = crate::macros::MacroScope::new(Default::default());
        let (mut file, used) = crate::parser::parse_owned_ctx(&session, rich.into_bytes(), None,
            2021, Some(scope), "test", Some(ctx), true).unwrap();
        let prep = crate::program::prepare_file(&mut file, &cfg);
        let metadata = crate::crate_image::file_meta(path, "test", &file, &used.unwrap(), &prep, false);
        let main = image(encode(&file));
        let part = file.part(&cfg).expect("deferred function");
        let body = file.ast.part.get().unwrap();
        assert!(part.bodies.iter().all(|(_, b)| b.is_ok()));
        let mut restored = restore(&mut crate::crate_image::decode(&metadata).unwrap(), main).unwrap();
        assert!(apply_part(path, &mut restored, part_bytes(&file, part, body), &cfg, false));
        verify_file(&restored, &file);
        let ast = &restored.ast;
        let body = ast.part.get().unwrap();
        assert!(!ast.gated_syntax().is_empty());
        macro_rules! covered {
            (hot, $f:ident) => {};
            (cold, $f:ident) => {
                assert!(!ast_slice!(cold, ast, $f).is_empty() || !ast_slice!(cold, body, $f).is_empty(),
                    "image fixture missed {}", stringify!($f));
            };
        }
        macro_rules! coverage { ($($loc:ident $f:ident: $t:ident),*) => { $(covered!($loc, $f);)* }; }
        ast_arrays!(coverage);

    }

    #[test]
    fn token_file_images_remap_source_ids_and_lazy_origins() {
        use crate::pm_tokens::{Span, TokenTree};
        let sess = std::sync::Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(&sess, &[]);
        let sources = std::sync::Arc::new(SourceRegistry::default());
        sources.source_id("/fake/earlier.rs");
        let path = "/fake/image-token.rs";
        sources.register(path, std::sync::Arc::from(&b"module construct"[..])).unwrap();
        let source = "// imported\néé source construct for an entire function\n";
        let imported = sources.register("/fake/image-import.rs", std::sync::Arc::from(source.as_bytes())).unwrap();
        let span = Span { file: imported, lo: 16, hi: source.trim_end().len() as u32, ..Span::DUMMY };
        fn set_spans(tokens: &mut [TokenTree], span: Span) {
            for t in tokens {
                t.set_span(span);
                if let TokenTree::Group(g) = t { set_spans(&mut g.stream.trees, span); }
            }
        }
        let mut stream = crate::builtins::lex_stream("pub fn f() -> u32 { concat!(\"one\", \"two\"); 3 }").unwrap();
        set_spans(&mut stream.trees, span);
        let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("test", path, "test", &cfg));
        let table = std::sync::Arc::new(crate::macros::MacroTable::default());
        let (mut f, used) = crate::parser::parse_token_stream(stream, path, 2021,
            Some(crate::macros::MacroScope::new(table)), ctx, sources, true).unwrap();
        let prep = crate::program::prepare_file(&mut f, &cfg);
        assert!(f.lazy.is_some());
        let main = image(encode(&f));
        let mut changed = main.to_vec();
        let descriptor = 16 + 6 * 24; // S_TOKEN_ORIGINS
        let offset = u64::from_le_bytes(changed[descriptor..descriptor + 8].try_into().unwrap()) as usize;
        changed[offset + 8 + 8 + 2] ^= 1; // one block: header, index, then the first row's head, file id, source lo delta
        assert!(!apply(path, &mut f, image(changed)));
        let metadata = crate::crate_image::file_meta(path, "test", &f, &used.unwrap(), &prep, false);
        let directory = extract_file_dir(path, f.source_hash(path), main).unwrap();
        let from_dir = |img| restore_from_dir(&mut crate::crate_image::decode(&metadata).unwrap(), img, &directory, &[]);
        assert!(from_dir(image(vec![0xa5; main.len()])).is_none(), "corrupt token-file image must fail restore");
        let lazy = from_dir(main).unwrap();
        assert!(lazy.token_input);
        let certified = restore_certified(&mut crate::crate_image::decode(&metadata).unwrap(), main).unwrap();
        verify_file(&lazy, &certified);
        let own = lazy.sources.as_ref().unwrap();
        assert_eq!(&*own.get(own.find(path).unwrap()).unwrap().src, b"module construct");
        let mut meta = crate::crate_image::decode(&metadata).unwrap();
        let mut restored = restore(&mut meta, main).unwrap();
        assert_ne!(restored.token_origins.get(0).unwrap().source.file, imported);
        verify_file(&restored, &f);
        let part = f.part(&cfg).unwrap();
        assert!(!part.token_origins.is_empty());
        let at = part.token_origins.get(0).unwrap().lo;
        let part_image = image(encode_part(&f).unwrap());
        assert!(apply_part(path, &mut restored, part_image, &cfg, false));
        assert!(same_origins(&f, &f.part.get().unwrap().token_origins, &restored, &restored.part.get().unwrap().token_origins));
        let mut program = crate::program::Program::new(&sess);
        for n in 0..5 { program.source_id(&format!("/fake/reserved-{n}.rs")); }
        restored.bind_sources(path, &program.sources).unwrap();
        program.file_paths.push(path.into());
        program.files.push(std::sync::Arc::new(restored));
        let loc = program.source_location(0, at);
        assert_eq!(loc.source.path(), "/fake/image-import.rs");
        assert_eq!((loc.span.lo, loc.span.hi), (span.lo, span.hi));
        assert_eq!(loc.source.bytes(), source.as_bytes());
    }

    /// agree.sh's warm rerun: `makepad check` reported E0658 for `pub a: u32 = 7` only cold.
    /// A file restored from its front image had no gated syntax (the parser's record, not one of
    /// the tree's arrays), so the warm check found nothing to gate.
    #[test]
    fn a_restored_file_keeps_the_gated_syntax_of_its_parse() {
        let sess = &std::sync::Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        let path = "gated.rs";
        let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("test", path, "test", &cfg));
        let table = std::sync::Arc::new(crate::macros::MacroTable::default());
        let (mut f, used) = crate::parser::parse_owned_ctx(sess,
            b"pub struct S { pub a: u32 = 7 }\npub fn f() -> u32 { let x = #[allow(unused)] 3; x }\n".to_vec(), None, 2021,
            Some(crate::macros::MacroScope::new(table)), "test", Some(ctx), false,
        ).unwrap();
        let prep = crate::program::prepare_file(&mut f, &cfg);
        let gates: Vec<&str> = f.ast.gated_syntax().iter().map(|g| g.0).collect();
        assert_eq!(gates, ["default_field_values", "stmt_expr_attributes"]);
        let metadata = crate::crate_image::file_meta(path, "test", &f, &used.unwrap(), &prep, false);
        let mut meta = crate::crate_image::decode(&metadata).unwrap();
        let restored = restore(&mut meta, image(encode(&f))).unwrap();
        assert_eq!(restored.ast.gated_syntax(), f.ast.gated_syntax());
        verify_file(&restored, &f);
    }

    /// A lazily parsed body in a local macro's output reports a parse error on a substituted
    /// fragment at its `$i` (rustc's 1:53), warm as cold: the fragments' `$x` positions
    /// (meta_origin) are in the file's image.
    #[test]
    fn a_restored_file_places_a_lazy_bodys_macro_error_as_its_parse_does() {
        let sess = &std::sync::Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        let path = "macro_body.rs";
        let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("test", path, "test", &cfg));
        let table = std::sync::Arc::new(crate::macros::MacroTable::default());
        let (mut cold, used) = crate::parser::parse_owned_ctx(sess,
            b"macro_rules! m { ($i:ident) => { fn f() { let x = 1 $i; } } }\nm!(y);\n".to_vec(), None, 2021,
            Some(crate::macros::MacroScope::new(table)), "test", Some(ctx), true,
        ).unwrap();
        assert!(!cold.meta_origin.is_empty());
        let prep = crate::program::prepare_file(&mut cold, &cfg);
        let metadata = crate::crate_image::file_meta(path, "test", &cold, &used.unwrap(), &prep, false);
        let mut meta = crate::crate_image::decode(&metadata).unwrap();
        let warm = restore(&mut meta, image(encode(&cold))).unwrap();
        verify_file(&warm, &cold);
        let error = |f: &ParsedFile| (0..f.ast.items.len() as u32).find_map(|i| f.lazy_body(crate::ast::ItemId(i), &cfg))
            .expect("a lazily parsed body").expect_err("the body does not parse");
        let cold_error = error(&cold);
        assert!(cold_error.starts_with("macro_body.rs:1:53: "), "{cold_error}");
        assert_eq!(error(&warm), cold_error);
    }

    /// A file's record (its metadata: skipped bodies, prepared blocks, and the ids a collected
    /// program keeps) holds one parse's numbering; an image of the same text that numbers it
    /// another way (one load skipped a body another parsed in its tree) is refused, not restored
    /// under the record. The image's numbering is the restored file's.
    #[test]
    fn a_record_is_restored_over_an_image_of_its_own_parse_only() {
        let sess = &std::sync::Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        let path = "numbered.rs";
        let parse = |lazy: bool| {
            let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("test", path, "test", &cfg));
            let table = std::sync::Arc::new(crate::macros::MacroTable::default());
            let (mut f, used) = crate::parser::parse_owned_ctx(sess,
                b"pub fn f(x: u32) -> u32 { let c = |y: u32| y + x; c(3) }\n".to_vec(), None, 2021,
                Some(crate::macros::MacroScope::new(table)), "test", Some(ctx), lazy,
            ).unwrap();
            let prep = crate::program::prepare_file(&mut f, &cfg);
            let meta = crate::crate_image::file_meta(path, "test", &f, &used.unwrap(), &prep, false);
            (f, meta)
        };
        let ((skipped, skipped_meta), (eager, eager_meta)) = (parse(true), parse(false));
        assert_ne!(skipped.numbering(), eager.numbering());
        let (skipped_image, eager_image) = (image(encode(&skipped)), image(encode(&eager)));
        let mut meta: crate::crate_image::FileMeta = crate::crate_image::decode(&skipped_meta).unwrap();
        let restored = restore(&mut meta, skipped_image).unwrap();
        assert_eq!(restored.numbering(), skipped.numbering());
        verify_file(&restored, &skipped);
        let mut meta: crate::crate_image::FileMeta = crate::crate_image::decode(&skipped_meta).unwrap();
        assert!(restore(&mut meta, eager_image).is_none(), "a record restored over another parse's image");
        let mut meta: crate::crate_image::FileMeta = crate::crate_image::decode(&eager_meta).unwrap();
        assert!(restore_certified(&mut meta, skipped_image).is_none(), "a collected file restored over another parse's image");
    }

    fn lazy_file(sess: &std::sync::Arc<crate::Session>) -> (ParsedFile, crate::cfg::CfgSet) {
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("test", "test.rs", "test", &cfg));
        let table = std::sync::Arc::new(crate::macros::MacroTable::default());
        let (mut f, _) = crate::parser::parse_owned_ctx(sess,
            b"pub fn f(x: u32) -> u32 { let y = #[allow(unused)] 3; (x + y) * 2 }".to_vec(), None, 2021,
            Some(crate::macros::MacroScope::new(table)), "test", Some(ctx), true,
        ).unwrap();
        crate::program::prepare_file(&mut f, &cfg);
        assert!(f.lazy.is_some());
        (f, cfg)
    }

    fn image(bytes: Vec<u8>) -> &'static [u8] {
        // The store aligns payloads to 8; emulate that without relying on Vec<u8>'s alignment.
        let mut words = vec![0u64; (bytes.len() + 7) / 8];
        let dst = unsafe { std::slice::from_raw_parts_mut(words.as_mut_ptr() as *mut u8, words.len() * 8) };
        dst[..bytes.len()].copy_from_slice(&bytes);
        let words = Box::leak(words.into_boxed_slice());
        unsafe { std::slice::from_raw_parts(words.as_ptr() as *const u8, bytes.len()) }
    }

    /// A part image built from the part before its publication.
    fn part_bytes(f: &ParsedFile, fp: &crate::parser::FilePart, a: &crate::ast::Ast) -> &'static [u8] {
        image(part_image(f, fp, a).unwrap().finish())
    }

    #[test]
    fn cold_main_and_part_map_before_publication_match_fresh_parse() {
        let sess = &std::sync::Arc::new(crate::Session::default());
        let (mut f, cfg) = lazy_file(sess);
        let main = image(encode(&f));
        assert!(heap_bytes(&f) > 0);
        assert!(apply("test.rs", &mut f, main));
        assert_eq!(heap_bytes(&f), 0);
        let (fresh, _) = lazy_file(sess);
        verify_file(&f, &fresh);
        let (mut fp, mut a) = crate::parser::parse_part(&f, &cfg);
        let part = part_bytes(&f, &fp, &a);
        assert!(a.exprs.heap_bytes() > 0);
        let gated = a.gated_syntax().to_vec();
        assert_eq!(gated.iter().map(|g| g.0).collect::<Vec<_>>(), ["stmt_expr_attributes"]);
        assert!(map_part("test.rs", &f, &mut fp, &mut a, part));
        assert_eq!(a.exprs.heap_bytes(), 0);
        assert_eq!(fp.toks.heap_bytes(), 0);
        // the gated syntax in the bodies (a run's app check reports it, E0658) is the parse's
        assert_eq!(a.gated_syntax(), gated, "the mapped part's gated syntax");
        // The warm path reads the same image to exactly the same ids and body ranges.
        let (mut warm, _) = lazy_file(sess);
        assert!(apply("test.rs", &mut warm, main));
        assert!(apply_part("test.rs", &mut warm, part, &cfg, false));
        assert_eq!(format!("{:?}", fp.bodies), format!("{:?}", warm.part.get().unwrap().bodies));
        assert_eq!(format!("{:?}", a.exprs), format!("{:?}", warm.ast.part.get().unwrap().exprs));
        assert_eq!(warm.ast.part.get().unwrap().gated_syntax(), gated, "the restored part's gated syntax");
    }

    #[test]
    fn huge_expr_span_survives_main_and_part_image_round_trip() {
        use crate::ast::{ExprId, ExprKind, SpanOverflow};
        let session = std::sync::Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(&session, &[]);
        let path = "large_span.rs";
        // Whitespace makes the span overflow without allocating thousands of AST nodes.
        let pad = " ".repeat(72_000);
        let source = format!("#[cfg(false)] const SKIP: [u8; 1] = [{pad}0];\n\
            const KEEP: [u8; 1] = [{pad}1];\nfn body() {{ let _ = [{pad}2]; }}");
        let starts: Vec<_> = source.match_indices("[ ").map(|(i, _)| i as u32).collect();
        assert_eq!(starts.len(), 3);
        let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("test", path, "test", &cfg));
        let macros = crate::macros::MacroScope::new(std::sync::Arc::new(crate::macros::MacroTable::default()));
        let (mut fresh, used) = crate::parser::parse_owned_ctx(&session, source.into_bytes(), None,
            2021, Some(macros), "test", Some(ctx), true).unwrap();
        let prep = crate::program::prepare_file(&mut fresh, &cfg);
        let metadata = crate::crate_image::file_meta(path, "test", &fresh, &used.unwrap(), &prep, false);
        let main = image(encode(&fresh));
        let part = fresh.part(&cfg).expect("deferred test body");
        assert!(part.bodies.iter().all(|(_, b)| b.is_ok()));
        let bytes = part_bytes(&fresh, part, fresh.ast.part.get().unwrap());
        let mut meta = crate::crate_image::decode(&metadata).unwrap();
        let mut restored = restore(&mut meta, main).unwrap();
        assert!(apply_part(path, &mut restored, bytes, &cfg, false));
        verify_file(&restored, &fresh);

        let ast = &restored.ast;
        for (tree, &lo) in [ast, ast.part.get().unwrap().as_ref()].into_iter().zip(&starts[1..]) {
            assert!(tree.cold().unwrap().expr_hi_overflow.is_mapped());
            let i = tree.exprs.iter().position(|e| e.lo == lo && matches!(e.kind(), ExprKind::Array(_))).unwrap();
            let id = ExprId(tree.base_of(0) + i as u32);
            let hi = lo + pad.len() as u32 + 3; // '[', digit, ']'
            assert_eq!(ast.expr_hi(id), hi);
            assert_eq!(ast.expr_span(id), (lo, hi));
            // parse_stripped reused the disabled item's ids. Only the retained array has a row.
            assert_eq!(&tree.cold().unwrap().expr_hi_overflow[..], &[SpanOverflow { id: id.0, hi }]);
        }
    }

    #[test]
    fn long_ident_path_seg_survives_front_image_round_trip() {
        use crate::ast::*;
        let session = std::sync::Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(&session, &[]);
        let path = "long_ident.rs";
        let ident = "x".repeat(300);
        let source = format!("use {ident}::Thing; fn check() {{ module::{ident}.{ident}::<u8>(1); }}");
        let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("test", path, "test", &cfg));
        let table = std::sync::Arc::new(crate::macros::MacroTable::default());
        let (mut file, used) = crate::parser::parse_owned_ctx(&session, source.into_bytes(), None, 2021,
            Some(crate::macros::MacroScope::new(table)), "test", Some(ctx), false,
        ).unwrap();
        let prep = crate::program::prepare_file(&mut file, &cfg);
        let metadata = crate::crate_image::file_meta(path, "test", &file, &used.unwrap(), &prep, false);
        let mut meta = crate::crate_image::decode(&metadata).unwrap();
        let restored = restore(&mut meta, image(encode(&file))).unwrap();
        verify_file(&restored, &file);

        let ast = &restored.ast;
        assert!(ast.cold().unwrap().path_seg_overflow.is_mapped());
        let UseTree::Path(import, child) = ast.cold().unwrap().use_items[0].tree else { panic!("expected use prefix") };
        let UseTree::Name(leaf, _) = *ast.use_tree(child) else { panic!("expected use name") };
        assert_eq!(restored.seg_text(leaf), "Thing");
        let (recv, call) = ast.exprs.iter().find_map(|e| match e.kind() {
            ExprKind::MethodCall(recv, row) => Some((recv, ast.row(row))),
            _ => None,
        }).expect("expected method call");
        let ExprKind::Path(recv) = ast.expr(recv).kind() else { panic!("expected receiver path") };
        let [module, last] = ast.segs(recv.segs) else { panic!("expected module and name") };
        assert_eq!(restored.seg_text(*module), "module");
        for seg in [import, *last, call.seg] {
            assert!(seg.is_overflow());
            assert_eq!(restored.seg_text(seg), ident);
        }
        assert!(ast.seg_args(*last).is_none());
        assert!(matches!(ast.gargs_kind(ast.seg_args(call.seg)), Some(GenericArgsKind::Angle(args)) if args.len() == 1));
        assert_eq!(call.args.len(), 1);
    }

    #[test]
    fn block_attrs_and_rows_survive_main_and_part_image_round_trip() {
        use crate::ast::*;
        let session = std::sync::Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(&session, &[]);
        let path = "rows.rs";
        let source = br#"
            mod m {
                #[cfg(false)]
                const SKIP: u32 = {
                    #![allow(dead_code)]
                    let Discard(Ignored { dead, .. }) = value;
                    let _: Path<Stripped = u16, Muted: Copy>;
                    let _: &dyn Fn(u16) -> u8;
                    0
                };
                pub(in crate::m) const VALUE: u32 = {
                    #![allow(unused)]
                    let crate::Wrap(crate::S { #[cfg(false)] gone, x, .. }) = crate::Wrap(crate::S { x: 1 });
                    x
                };
            }
            struct S { x: u32 }
            struct Wrap(S);
            fn check<F: Fn(u32) -> i32, I: Iterator<Item = u32>, T: Trait<Assoc: Copy>>(x: u32) {
                #![allow(unused)]
                let Wrap(S { #[cfg(false)] gone, x }) = Wrap(S { x });
                let _args = format_args!("{}", x);
                let _: Path<Item = u8, Other: Copy>;
                let _: &dyn Fn(i32) -> u32;
                { #![allow(unused_mut)] x };
            }
        "#;
        let parse = || {
            let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("test", path, "test", &cfg));
            let mut table = crate::macros::MacroTable::default();
            table.s2_fmt = true;
            // The automatic outline keeps inner attributes eager. Force this body to be
            // deferred so the image exercises a nonempty attribute table at both bases.
            let mut toks = Vec::new();
            crate::lexer::lex(source, 2021, &mut toks).map_err(|e| (e.pos, e.msg)).unwrap();
            let mut parser = crate::parser::Parser::new(&session, source, toks, 2021);
            parser.lazy_bodies = true;
            parser.bctx = Some(ctx);
            parser.macros = Some(crate::macros::MacroScope::new(std::sync::Arc::new(table)));
            parser.krate = "test".into();
            parser.parse_file().map_err(|e| (e.pos, e.msg)).unwrap();
            assert!(parser.ext.is_empty(), "fixture headers have no macro expansions");
            let mut file = ParsedFile {
                authored_n: 0, authored_patches: Box::default(),
                src: source.to_vec().into(), src_len: source.len() as u32, ast: parser.ast,
                toks: parser.toks.into_packed().into(),
                lazy: Some(Box::new(crate::parser::LazyCtx {
                    krate: "test".into(), path: path.into(), module_path: "test".into(),
                    mods: Vec::new(), s2_fmt: true,
                })).into(),
                ..crate::parser::parse_owned(&session, Vec::new(), 2021).unwrap()
            };
            let prep = crate::program::prepare_file(&mut file, &cfg);
            let meta = crate::crate_image::file_meta(path, "test", &file, &parser.macros.unwrap().finish(), &prep, false);
            (file, meta)
        };
        let (fresh, meta) = parse();
        let main = image(encode(&fresh));
        let part = fresh.part(&cfg).expect("deferred body");
        let body = fresh.ast.part.get().unwrap();
        assert!(part.bodies.iter().all(|(_, b)| b.is_ok()), "{:?}", part.bodies);
        let part_img = part_bytes(&fresh, part, body);
        let mut meta = crate::crate_image::decode(&meta).unwrap();
        let mut restored = restore(&mut meta, main).unwrap();
        assert!(apply_part(path, &mut restored, part_img, &cfg, false));
        verify_file(&restored, &fresh);

        let ast = &restored.ast;
        let body = ast.part.get().unwrap();
        assert!(ast.items.iter().any(|it| matches!(it.vis().kind(), VisKind::In(row) if ast.row(row).segs.len() == 2)));
        assert_eq!(ast.cold().unwrap().block_attrs.len(), 1, "cfg-stripped block left an attribute row");
        // parse_stripped discards blocks but retains flat generic lists and their rows.
        assert!(ast.cold().unwrap().generic_arg_lists.iter().any(|g| matches!(g.kind(),
            GenericArgKind::Binding(r) if restored.text(ast.row(r).name) == "Stripped")));
        assert!(ast.cold().unwrap().generic_arg_lists.iter().any(|g| matches!(g.kind(),
            GenericArgKind::Constraint(r) if restored.text(ast.row(r).name) == "Muted")));
        assert_eq!(ast.cold().unwrap().paren_args.len(), 2, "stripped and retained Fn argument rows");
        assert!(body.cold().unwrap().let_stmts.iter().any(LetStmt::is_super), "format_args! temporary");
        assert!(body.cold().unwrap().field_exprs.iter().any(FieldExpr::is_shorthand));
        assert!(body.cold().unwrap().field_pats.iter().any(FieldPat::is_shorthand));
        assert_eq!(ast.cold().unwrap().tuple_struct_pats.len(), 1, "cfg-stripped tuple pattern left a row");
        assert_eq!(ast.cold().unwrap().struct_pats.len(), 1, "cfg-stripped struct pattern left a row");
        for (tree, main) in [(ast, true), (body.as_ref(), false)] {
            assert!(tree.cold().unwrap().tuple_struct_pats.is_mapped() && tree.cold().unwrap().struct_pats.is_mapped());
            let outer = tree.pats.iter().find_map(|pat| match *pat {
                Pat::TupleStruct(r) => {
                    let row = ast.row(r);
                    (restored.seg_text(*ast.segs(row.path.segs).last()?) == "Wrap").then_some(row)
                }
                _ => None,
            }).expect("Wrap pattern in this image");
            let [child] = ast.list(outer.fields) else { panic!("Wrap must have one field") };
            let Pat::Struct(r) = *ast.pat(*child) else { panic!("expected nested S pattern") };
            let row = ast.row(r);
            assert_eq!(restored.seg_text(*ast.segs(row.path.segs).last().unwrap()), "S");
            assert_eq!(row.rest(), main, "only the eager pattern has a trailing ..");
            let [field] = ast.list(row.fields()) else { panic!("only the enabled field should survive") };
            assert_eq!(restored.text(field.name), "x");
            assert!(matches!(ast.pat(field.pat), Pat::Ident { name, .. } if restored.text(*name) == "x"));
            assert!(tree.cold().unwrap().block_attrs.is_mapped());
            assert!(tree.cold().unwrap().block_attrs.windows(2).all(|pair| pair[0].block.0 < pair[1].block.0));
            assert!(!tree.cold().unwrap().block_attrs.is_empty());
            for (i, block) in tree.blocks.iter().enumerate() {
                let id = BlockId(tree.base_of(3) + i as u32);
                let attrs = ast.block_attrs(id);
                assert_eq!(attrs, fresh.ast.block_attrs(id));
                assert_eq!(block.has_attrs(), !ast.list(attrs).is_empty());
            }
            assert!(tree.cold().unwrap().generic_arg_lists.iter().any(|g| matches!(g.kind(),
                GenericArgKind::Binding(r) if restored.text(ast.row(r).name) == "Item")));
            assert!(tree.cold().unwrap().generic_arg_lists.iter().any(|g| matches!(g.kind(),
                GenericArgKind::Constraint(r) if ast.row(r).bounds.len() == 1)));
            assert!(tree.cold().unwrap().generic_args.iter().any(|g| matches!(g.kind(),
                GenericArgsKind::Paren(r) if ast.row(r).inputs.len() == 1 && ast.row(r).ret.is_some())));
        }
    }

    #[test]
    fn cold_part_rejection_keeps_the_parse() {
        let sess = &std::sync::Arc::new(crate::Session::default());
        let (f, cfg) = lazy_file(sess);
        let (mut fp, mut a) = crate::parser::parse_part(&f, &cfg);
        let before = format!("{:?}", a.exprs);
        let mut bytes = part_image(&f, &fp, &a).unwrap().finish();
        bytes[0] ^= 1; // invalid image header
        assert!(!map_part("test.rs", &f, &mut fp, &mut a, image(bytes)));
        assert_eq!(before, format!("{:?}", a.exprs));
        assert!(!fp.toks.is_mapped());
        let text = b"expanded fragment ".repeat(128);
        fp.ext = text.clone().into();
        let compressed = part_bytes(&f, &fp, &a);
        let frame = Reader::new(compressed).unwrap().bytes(0, P_EXT_LZ4).unwrap();
        let at = frame.as_ptr() as usize - compressed.as_ptr() as usize;
        let mut bad = compressed.to_vec();
        // The block produces bytes beyond this declared length.
        bad[at..at + 4].copy_from_slice(&0u32.to_le_bytes());
        assert!(!map_part("test.rs", &f, &mut fp, &mut a, image(bad)));
        assert_eq!(&fp.ext[..], text);
        let bases = (fp.src_base as usize, fp.tok_base as usize, fp.rules_base as usize);
        let (restored, _) = part_from_image("test.rs", a.bases(), bases, compressed, &mut f.sources.clone(), true).unwrap();
        assert_eq!(restored.ext.frame(), Some(frame));
        assert_eq!(restored.ext.len(), text.len());
        assert_eq!(&restored.ext[..], text);
        // A structurally valid image with different body ids must also leave the parse intact.
        let mut bytes = part_image(&f, &fp, &a).unwrap().finish();
        let table = 16 + 4 * 24; // P_BODIES section descriptor
        let at = u64::from_le_bytes(bytes[table..table + 8].try_into().unwrap()) as usize;
        bytes[at + 4] ^= 1;
        assert!(!map_part("test.rs", &f, &mut fp, &mut a, image(bytes)));
        assert_eq!(before, format!("{:?}", a.exprs));
        assert!(!fp.toks.is_mapped());
        assert_eq!(&fp.ext[..], text);
        assert!(map_part("test.rs", &f, &mut fp, &mut a, compressed));
        assert!(fp.ext.frame().is_none(), "cold parse retained its expansion buffer");
    }

    #[test]
    fn compressed_src_and_compact_toks_round_trip_and_preserve_verify() {
        let sess = &std::sync::Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        let path = "compressed_roundtrip.rs";
        let mut src = String::from("#![allow(unused)]\nmacro_rules! gen_fn { ($n:ident, $k:expr) => { #[inline] pub fn $n(x: u32) -> u32 { let v: Option<Vec<u32>> = None; if x >= $k && v.is_none() { x + $k } else { 0 } } }; }\n");
        for i in 0..40u32 {
            src.push_str(&format!("gen_fn!(f_{i}, {i});\npub fn plain_{i}(a: u32, b: u32) -> u32 {{ let s = a + b + {i}; s * 2 }}\n"));
        }
        let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("test", path, "test", &cfg));
        let table = std::sync::Arc::new(crate::macros::MacroTable::default());
        let (mut cold, used) = crate::parser::parse_owned_ctx(
            sess,
            src.as_bytes().to_vec(),
            None,
            2021,
            Some(crate::macros::MacroScope::new(table)),
            "test",
            Some(ctx.clone()),
            true,
        )
        .unwrap();
        let prep = crate::program::prepare_file(&mut cold, &cfg);
        let raw_src_len = cold.src.len();
        let raw_tok_bytes = cold.toks.words().len() * 4;
        let bytes = encode(&cold);
        let mapped = image(bytes);
        let r = Reader::new(mapped).unwrap();
        let src_sec = r.bytes(0, S_SRC_LZ4).expect("large file should use S_SRC_LZ4");
        let tok_sec = r.slice::<u32>(1, S_TOKS_COMPACT).expect("large file should use S_TOKS_COMPACT");
        assert!(src_sec.len() < raw_src_len / 2, "S_SRC_LZ4={} vs raw={}", src_sec.len(), raw_src_len);
        assert!(tok_sec.len() * 4 < raw_tok_bytes / 2, "S_TOKS_COMPACT={} vs raw={}", tok_sec.len() * 4, raw_tok_bytes);

        let metadata = crate::crate_image::file_meta(path, "test", &cold, &used.unwrap(), &prep, false);
        let mut meta = crate::crate_image::decode(&metadata).unwrap();
        let warm = restore(&mut meta, mapped).unwrap();
        // Warm restore must hold 0 heap bytes for both deferred src and compact toks before read!
        assert_eq!(warm.src.heap_bytes(), 0);
        assert_eq!(warm.toks.heap_bytes(), 0);
        assert!(warm.src.is_mapped() && warm.toks.is_mapped() && warm.toks.is_sparse());
        verify_file(&warm, &cold);

        let mut meta2 = crate::crate_image::decode(&metadata).unwrap();
        let cert = restore_certified(&mut meta2, mapped).unwrap();
        assert_eq!(cert.src.heap_bytes(), 0);
        assert_eq!(cert.toks.heap_bytes(), 0);
        verify_file(&cert, &cold);

        // Cold apply keeps cold source in OnceLock (no re-decompress) and drops token heap.
        let mut applied = cold;
        assert!(apply(path, &mut applied, mapped));
        assert_eq!(applied.toks.heap_bytes(), 0);
        assert!(applied.src.is_mapped() && applied.toks.is_sparse());
        verify_file(&applied, &warm);
    }

    /// Files parsed into token columns write and restore their token sections as the row parse
    /// did: S_TOKS (a small file) and S_TOKS_COMPACT (a large one) hold the row encoding's
    /// tokens, the restored file passes the RELAX_FRONT_VERIFY comparison, a sparse restore
    /// materializes every token, and the lazily parsed part publishes the row encoding too.
    #[test]
    fn front_image_verify_after_soa_parse() {
        let sess = &std::sync::Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        let path = "soa_image.rs";
        let small = "pub fn small(v: Vec<Vec<u8>>) -> usize { v.len() >> 1 }\n".to_string();
        let mut large = String::from("macro_rules! mk { ($n:ident) => { pub fn $n(v: Vec<Vec<u32>>) -> u32 { if v.len() >= 2 { 1 } else { 0 } } }; }\n");
        for i in 0..24u32 {
            large.push_str(&format!("mk!(m_{i});\npub fn f_{i}(a: Option<Vec<u32>>, b: u32) -> u32 {{ let x: Vec<Vec<u8>> = Vec::new(); if b >> 1 >= {i} && a.is_some() {{ b }} else {{ x.len() as u32 }} }}\n"));
        }
        for (src, section) in [(small, S_TOKS), (large, S_TOKS_COMPACT)] {
            let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("test", path, "test", &cfg));
            let table = std::sync::Arc::new(crate::macros::MacroTable::default());
            let (mut cold, used) = crate::parser::parse_owned_ctx(sess, src.into_bytes(), None, 2021,
                Some(crate::macros::MacroScope::new(table)), "test", Some(ctx), true).unwrap();
            assert!(!cold.authored_patches.is_empty(), "`>>` splits are authored patches");
            let rows = cold.toks.to_vec();
            assert_eq!(cold.toks.words(), crate::packed::PackedToks::encode(&rows).words(), "column parse packs as the row encoding");
            let prep = crate::program::prepare_file(&mut cold, &cfg);
            let mapped = image(encode(&cold));
            assert!(Reader::new(mapped).unwrap().slice::<u32>(1, section).is_some(), "token section {section}");
            let metadata = crate::crate_image::file_meta(path, "test", &cold, &used.unwrap(), &prep, false);
            let warm = restore(&mut crate::crate_image::decode(&metadata).unwrap(), mapped).unwrap();
            verify_file(&warm, &cold);
            assert_eq!(warm.toks.to_vec(), rows, "restored tokens materialize as parsed");
            if let Some(part) = cold.part(&cfg) {
                let toks = part.toks.to_vec();
                assert_eq!(part.toks.words(), crate::packed::PackedToks::encode(&toks).words(), "part packs as the row encoding");
                assert!(part.bodies.iter().all(|(_, b)| b.is_ok()), "{:?}", part.bodies);
            }
        }
    }

    /// A skeleton-lexed file (W2.3a): its compact token section is marked as a skeleton lex and
    /// re-lexes to the same `T::LazyBody` tokens, `S_LAZY_FLAGS` restores the body flags, the image
    /// applies over the parse, the restored file passes the RELAX_FRONT_VERIFY comparison, and its
    /// lazily parsed bodies match a full lex's parse of the same text.
    #[test]
    fn compact_toks_skeleton_roundtrip_and_front_verify() {
        let sess = &std::sync::Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        let path = "skeleton_image.rs";
        let mut src = String::from("macro_rules! mk { ($n:ident) => { pub fn $n() -> u32 { 1 } }; }\n");
        for i in 0..24u32 {
            src.push_str(&format!("mk!(m_{i});\npub fn f_{i}(a: Option<Vec<u32>>, b: u32) -> u32 {{ let v = vec![b >> 1, {i}]; if v[0] >= {i} && a.is_some() {{ b }} else {{ v.len() as u32 }} }}\n"));
        }
        src.push_str("fn empty() {}\n");
        let parse = |skeleton: bool| {
            let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("test", path, "test", &cfg));
            let table = std::sync::Arc::new(crate::macros::MacroTable::default());
            let pre = skeleton.then(|| crate::lexer::lex_skeleton_soa(src.as_bytes(), 2021).unwrap());
            crate::parser::parse_owned_ctx(sess, src.clone().into_bytes(), pre, 2021,
                Some(crate::macros::MacroScope::new(table)), "test", Some(ctx), true).unwrap()
        };
        let (mut cold, used) = parse(true);
        assert!(cold.skeleton_lex, "skeleton parse");
        assert_eq!(cold.lazy_flags.len(), 25, "one flags row per lazy body: {:?}", cold.lazy_flags);
        assert!(cold.lazy_flags.iter().all(|(t, _)| cold.toks.at(t as usize).kind == crate::lexer::T::LazyBody), "rows name LazyBody tokens");
        assert!(!cold.authored_patches.is_empty(), "header `>>` splits stay authored patches");
        let prep = crate::program::prepare_file(&mut cold, &cfg);
        let mapped = image(encode(&cold));
        let r = Reader::new(mapped).unwrap();
        let compact = r.slice::<u32>(1, S_TOKS_COMPACT).expect("compact token section");
        assert!(crate::compact_toks::compact_is_skeleton(compact), "compact section marks the skeleton lex");
        let metadata = crate::crate_image::file_meta(path, "test", &cold, &used.unwrap(), &prep, false);
        let warm = restore(&mut crate::crate_image::decode(&metadata).unwrap(), mapped).unwrap();
        assert!(warm.skeleton_lex && warm.lazy_flags == cold.lazy_flags, "S_LAZY_FLAGS round trip");
        assert_eq!(warm.toks.to_vec(), cold.toks.to_vec(), "restored skeleton tokens materialize as parsed");
        verify_file(&warm, &cold);
        // the image applies over a fresh skeleton parse of the same text
        let (mut again, _) = parse(true);
        crate::program::prepare_file(&mut again, &cfg);
        assert!(apply(path, &mut again, mapped), "image applies over its parse");
        // the full lex: no skeleton mark, and the restored file's bodies parse as its bodies do
        let (mut full, _) = parse(false);
        assert!(!full.skeleton_lex && full.lazy_flags.is_empty());
        crate::program::prepare_file(&mut full, &cfg);
        let full_img = image(encode(&full));
        let full_compact = Reader::new(full_img).unwrap().slice::<u32>(1, S_TOKS_COMPACT).expect("full compact section");
        assert!(!crate::compact_toks::compact_is_skeleton(full_compact));
        assert!(!apply(path, &mut again, full_img), "a full lex's image is not the skeleton parse's");
        crate::parser::verify_lazy_parse(path, &warm, &full, &cfg);
        let part = warm.part(&cfg).expect("deferred bodies");
        // the 25 skeleton bodies and the 24 `mk!` expansions' bodies, which body_outline defers
        assert_eq!(part.bodies.iter().count(), 49);
        assert!(part.bodies.iter().all(|(_, b)| b.is_ok()), "{:?}", part.bodies);
    }

    #[test]
    fn front_write_toks_section_matches_relex_byte_for_byte() {
        let session = std::sync::Arc::new(crate::Session::default());
        let src = format!("#[r#inline] fn f(x: Vec<Vec<u32>>) {{ {} }}", "let _ = 1; ".repeat(24));
        let mut pf = crate::parser::parse_owned(&session, src.into_bytes(), 2021).unwrap();
        assert!(pf.authored_n > 64 && !pf.authored_patches.is_empty());
        let encode_tokens = |file: &ParsedFile| {
            let mut writer = Writer::default();
            write_toks_section(&mut writer, file);
            writer.finish()
        };
        let logged = encode_tokens(&pf);
        assert!(Reader::new(image(logged.clone())).unwrap().slice::<u32>(0, S_TOKS_COMPACT).is_some());
        pf.authored_n = 0;
        assert_eq!(logged, encode_tokens(&pf), "image bytes differ from the re-lex fallback");
    }

    fn source_section(pf: &ParsedFile, force: bool) -> Reader {
        let mut w = Writer::default();
        write_src_section(&mut w, pf, force);
        Reader::new(image(w.finish())).unwrap()
    }

    #[test]
    fn write_src_section_provenance_rejects_registered_held_and_divergent_bytes() {
        let session = std::sync::Arc::new(crate::Session::default());
        let dir = std::env::temp_dir().join(format!("relax-origin-image-{}", std::process::id()));
        let crate_dir = dir.join(".cargo/registry/src/provenance-test");
        std::fs::create_dir_all(&crate_dir).unwrap();
        let path = crate::vfs::normalize_path(&crate_dir.join("lib.rs").to_string_lossy());
        let disk = format!("fn f() {{}} // {}a", "x".repeat(512)).into_bytes();
        let mut edit = disk.clone();
        *edit.last_mut().unwrap() = b'b';
        std::fs::write(&path, &disk).unwrap();
        let parse = |registry: std::sync::Arc<SourceRegistry>, src: &[u8]| {
            let mut f = crate::parser::parse_owned(&session, src.to_vec(), 2021).unwrap();
            *f.sources = Some(registry);
            f.source_hash(&path);
            f
        };
        let registry = std::sync::Arc::new(SourceRegistry::default());
        let snapshot = registry.get(registry.source_id(&path)).unwrap();
        let direct = parse(registry.clone(), &snapshot.src);
        assert!(source_section(&direct, false).bytes(0, S_SRC_DISK).is_some());
        assert!(source_section(&parse(registry, &edit), false).bytes(0, S_SRC_LZ4).is_some(), "divergent parser source");
        let registry = std::sync::Arc::new(SourceRegistry::default());
        registry.register(&path, std::sync::Arc::from(&edit[..])).unwrap();
        assert!(source_section(&parse(registry, &edit), false).bytes(0, S_SRC_LZ4).is_some(), "registered bytes");
        let registry = std::sync::Arc::new(SourceRegistry::default());
        crate::vfs::hold_read(&path, Some(std::sync::Arc::from(&edit[..])));
        let held = registry.get(registry.source_id(&path)).unwrap();
        crate::vfs::release_read(Some(&path));
        assert!(source_section(&parse(registry, &held.src), false).bytes(0, S_SRC_LZ4).is_some(), "held bytes");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn write_src_section_skips_disk_read_only_for_immutable_disk_authored_files() {
        let session = std::sync::Arc::new(crate::Session::default());
        let dir = std::env::temp_dir().join(format!("relax-origin-read-{}", std::process::id()));
        let immutable = dir.join(".cargo/registry/src/provenance-test");
        std::fs::create_dir_all(&immutable).unwrap();
        let disk = format!("fn f() {{}} // {}a", "x".repeat(512)).into_bytes();
        let mut edit = disk.clone();
        *edit.last_mut().unwrap() = b'b';
        for (dir, shortcut) in [(&dir, false), (&immutable, true)] {
            let path = crate::vfs::normalize_path(&dir.join("lib.rs").to_string_lossy());
            std::fs::write(&path, &disk).unwrap();
            let registry = std::sync::Arc::new(SourceRegistry::default());
            let snapshot = registry.get(registry.source_id(&path)).unwrap();
            let mut f = crate::parser::parse_owned(&session, snapshot.src.to_vec(), 2021).unwrap();
            *f.sources = Some(registry);
            f.source_hash(&path);
            // Change only the test's disk copy after the proven read. This makes an
            // accidental reread (or a missing forced reread) observable in the section.
            std::fs::write(&path, &edit).unwrap();
            assert_eq!(source_section(&f, false).bytes(0, S_SRC_DISK).is_some(), shortcut);
            assert!(source_section(&f, true).bytes(0, S_SRC_LZ4).is_some(), "forced write skipped verification");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn disk_backed_src_restores_and_rejects_modified_or_deleted_file() {
        let sess = &std::sync::Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        let dir = std::env::temp_dir().join(format!("relax-disk-src-{}-{}", std::process::id(), crate::pack::nonce()));
        std::fs::create_dir_all(&dir).unwrap();
        let file_path = dir.join("dep.rs");
        let path = file_path.to_string_lossy().into_owned();
        let mut src = String::from("macro_rules! id { ($x:ident) => { pub fn $x() -> u32 { 7 } }; }\n");
        for i in 0..30u32 {
            src.push_str(&format!("pub fn helper_{i}(v: u32) -> u32 {{ v + {i} }}\nid!(gen_{i});\n"));
        }
        std::fs::write(&file_path, src.as_bytes()).unwrap();
        let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("test", &path, "test", &cfg));
        let table = std::sync::Arc::new(crate::macros::MacroTable::default());
        let (mut cold, used) = crate::parser::parse_owned_ctx(
            sess,
            src.as_bytes().to_vec(),
            None,
            2021,
            Some(crate::macros::MacroScope::new(table)),
            "test",
            Some(ctx),
            false,
        )
        .unwrap();
        let _ = cold.source_hash(&path);
        let prep = crate::program::prepare_file(&mut cold, &cfg);
        let mapped = image(image_inner(&cold, true).finish());
        let r = Reader::new(mapped).unwrap();
        let disk_sec = r.bytes(0, S_SRC_DISK).expect("forced disk-backed image should emit S_SRC_DISK");
        assert!(disk_sec.len() < cold.src_len as usize, "S_SRC_DISK={} vs authored={}", disk_sec.len(), cold.src_len);

        let metadata = crate::crate_image::file_meta(&path, "test", &cold, &used.unwrap(), &prep, false);
        let mut meta = crate::crate_image::decode(&metadata).unwrap();
        let restored = restore(&mut meta, mapped).unwrap();
        assert_eq!(restored.src.heap_bytes(), 0);
        verify_file(&restored, &cold);

        let directory = extract_file_dir(&path, meta.hash, mapped).unwrap();
        assert!(extract_file_dir("other.rs", meta.hash, mapped).is_none());
        assert!(extract_file_dir(&path, meta.hash ^ 1, mapped).is_none());
        let from_dir = |img, roots: &[std::path::PathBuf]| {
            restore_from_dir(&mut crate::crate_image::decode(&metadata).unwrap(), img, &directory, roots)
        };
        assert!(from_dir(image(vec![0xa5; mapped.len()]), &[]).is_none(), "corrupt disk-backed image must fail restore");
        verify_file(&from_dir(mapped, &[]).unwrap(), &restored);

        // Modifying the file on disk (even keeping exact same byte length!) must reject restore cleanly.
        let mut modified = src.into_bytes();
        modified[0] = b' ';
        std::fs::write(&file_path, &modified).unwrap();
        let mut meta_mod = crate::crate_image::decode(&metadata).unwrap();
        assert!(restore(&mut meta_mod, mapped).is_none(), "modified disk file must miss restore");

        // Deleting the file on disk must also reject both restore and restore_certified cleanly.
        std::fs::remove_file(&file_path).unwrap();
        let mut meta_del = crate::crate_image::decode(&metadata).unwrap();
        assert!(restore(&mut meta_del, mapped).is_none(), "deleted disk file must miss restore");
        let mut meta_del_cert = crate::crate_image::decode(&metadata).unwrap();
        assert!(restore_certified(&mut meta_del_cert, mapped).is_none(), "deleted disk file must miss restore_certified");
        let mut meta = crate::crate_image::decode(&metadata).unwrap();
        assert!(restore_certified_with_tree(&mut meta, mapped, &[dir.join("external")]).is_none());
        let mut meta = crate::crate_image::decode(&metadata).unwrap();
        assert!(restore_certified_with_tree(&mut meta, mapped, std::slice::from_ref(&dir)).is_some());
        assert!(from_dir(mapped, &[]).is_none());
        assert!(from_dir(mapped, std::slice::from_ref(&dir)).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&PRECOMPILE_FILES, relax_session::sync::Mutex::new(Vec::new()));
    reset(&MAPPED_FILES, AtomicU64::new(0));
    reset(&MAPPED_BYTES, AtomicU64::new(0));
    reset(&RECORDED_FILES, AtomicU64::new(0));
    reset(&RECORDED_BYTES, AtomicU64::new(0));
    reset(&MISMATCHED, AtomicU64::new(0));
    reset(&PARTS_MAPPED, AtomicU64::new(0));
    reset(&PARTS_RECORDED, AtomicU64::new(0));
    reset(&PARTS_DEFERRED, AtomicU64::new(0));
    reset(&PART_DEMANDS, AtomicU64::new(0));
    reset(&PART_FALLBACKS, AtomicU64::new(0));
    crate::packed::clear_sparse_cache();
}
