//! Native built-in macros (builtins lane).
//!
//! - proc macros (derives and function-like) go through the JIT proc-macro host (pmhost.rs);
//! - derive input preparation (cfg_eval, derive attrs removed);
//! - the std built-ins those expansions use: file!, line!, column!, module_path!, env!,
//!   option_env!, stringify!, concat!, include_str!, include_bytes!.
//!
//! Expansion produces source text that the parser lexes and parses in place, like a
//! `macro_rules!` expansion (positions map back to the call site). A `macro_rules!` of the
//! same name, visible at the call, wins (it is looked up first).

use crate::cfg::CfgSet;
use crate::lexer::{Tok, T};
use crate::tg;
use crate::tokbuf::TokBuf;
use crate::parser::lazy_bodies::{SegRef, TokSeq};
use crate::pm::{Delimiter, Group, LineColumn, Punct, Spacing, Span, TokenStream, TokenTree};
#[cfg(test)]
use crate::pm::{Ident, Literal};
use crate::source::{SourceSpan, TokenOrigin};

// ---------------------------------------------------------------- per-file context

/// What the built-ins need to know about the file being parsed.
pub struct FileCtx {
    /// crate name as Relax knows it (`makepad_widgets`)
    pub krate: String,
    /// path of the file (as Relax loaded it)
    pub path: String,
    /// `file!()`: relative to the workspace root when inside it (as cargo passes it to rustc)
    pub file_macro: String,
    /// module path of the file's root (`makepad_widgets::button`)
    pub module_path: String,
    pub cfg: CfgSet,
    /// `CARGO_MANIFEST_DIR`, `CARGO_PKG_NAME`, `CARGO_PKG_VERSION`
    pub manifest_dir: String,
    pub pkg_name: String,
    pub pkg_version: String,
    /// line!() and column!() in a region copied from another text count from there
    /// (parser::LineOrigins)
    pub line_origins: crate::parser::LineOrigins,
    /// the crate's graph node and compile-time environment (crates::CrateEnv): `env!`,
    /// `option_env!` and the proc macros it calls read it, and late inputs are noted under its
    /// node. None: the crate's name finds them (crates::crate_env_named).
    pub env: Option<std::sync::Arc<crate::crates::CrateEnv>>,
    lines: std::cell::OnceCell<Vec<u32>>,
    continuations: std::cell::OnceCell<Vec<u32>>,
}

// Process-wide, by the file's directory: files parse on many worker threads, and the walk up
// to the manifest (a stat per level) and the manifest reads are the same for every file.
static BY_DIR: relax_session::sync::Mutex<Option<crate::fxhash::HashMap<String, (String, String, String, String)>>> = relax_session::sync::Mutex::new(None);

/// Per crate root: (manifest dir, package name, version, workspace root).
fn crate_meta(path: &str) -> (String, String, String, String) {
    let fdir = crate::program::dir_of(path);
    if let Some(v) = BY_DIR.lock().unwrap().as_ref().and_then(|m| m.get(fdir).cloned()) {
        return v;
    }
    let v = crate_meta_uncached(path);
    BY_DIR.lock().unwrap().get_or_insert_with(Default::default).insert(fdir.to_string(), v.clone());
    v
}

fn crate_meta_uncached(path: &str) -> (String, String, String, String) {
    crate::memo_local! {
        static CACHE: std::cell::RefCell<crate::fxhash::HashMap<String, (String, String, String, String)>>;
    }
    let mut dir = std::path::Path::new(path).parent().map(|p| p.to_path_buf());
    let mut manifest: Option<std::path::PathBuf> = None;
    while let Some(d) = dir {
        if crate::vfs::exists(d.join("Cargo.toml")) {
            manifest = Some(d.clone());
            break;
        }
        dir = d.parent().map(|p| p.to_path_buf());
    }
    let mdir = match manifest {
        Some(m) => m,
        None => return (crate::program::dir_of(path).to_string(), String::new(), String::new(), String::new()),
    };
    let key = mdir.to_string_lossy().into_owned();
    if let Some(v) = CACHE.with(|c| c.borrow().get(&key).cloned()) {
        return v;
    }
    let toml = crate::vfs::read_to_string(mdir.join("Cargo.toml")).unwrap_or_default();
    let (name, mut version, ver_ws) = package_fields(&toml);
    // workspace root: the nearest ancestor (or self) whose Cargo.toml has [workspace]
    let mut ws = String::new();
    let mut d = Some(mdir.clone());
    while let Some(x) = d {
        if let Ok(t) = crate::vfs::read_to_string(x.join("Cargo.toml")) {
            if is_workspace_manifest(&t) {
                ws = x.to_string_lossy().into_owned();
                if ver_ws {
                    version = workspace_version(&t);
                }
                break;
            }
        }
        d = x.parent().map(|p| p.to_path_buf());
    }
    let v = (key.clone(), name, version, ws);
    CACHE.with(|c| c.borrow_mut().insert(key, v.clone()));
    v
}

/// `[package]` name and version (`version.workspace = true` -> the bool).
fn package_fields(toml: &str) -> (String, String, bool) {
    let (mut name, mut version, mut ws) = (String::new(), String::new(), false);
    let mut in_pkg = false;
    for l in toml.lines() {
        let l = l.trim();
        if l.starts_with('[') {
            in_pkg = l == "[package]";
            continue;
        }
        if !in_pkg {
            continue;
        }
        if let Some((k, v)) = l.split_once('=') {
            let (k, v) = (k.trim(), v.trim());
            match k {
                "name" => name = v.trim_matches('"').to_string(),
                "version" => version = v.trim_matches('"').to_string(),
                "version.workspace" => ws = v == "true",
                _ => {}
            }
        }
    }
    (name, version, ws)
}

fn workspace_version(toml: &str) -> String {
    let mut in_pkg = false;
    for l in toml.lines() {
        let l = l.trim();
        if l.starts_with('[') {
            in_pkg = l == "[workspace.package]";
            continue;
        }
        if in_pkg {
            if let Some((k, v)) = l.split_once('=') {
                if k.trim() == "version" {
                    return v.trim().trim_matches('"').to_string();
                }
            }
        }
    }
    String::new()
}

/// `"..".parse::<TokenStream>()` on Relax's token model: Relax's lexer (call-site spans).
pub fn lex_stream(s: &str) -> Option<TokenStream> {
    let mut toks = Vec::new();
    crate::lexer::lex(s.as_bytes(), 2021, &mut toks).ok()?;
    let cs = Span::call_site();
    to_stream(s.as_bytes(), &toks, 0, toks.len().saturating_sub(1), &|_lo, _hi| cs)
}

static ROOT: std::sync::OnceLock<Option<crate::resolve::FileRoot>> = std::sync::OnceLock::new();

/// The path `file!()` names for source file `path`, as cargo passes it to rustc: a path
/// package's file under the run's workspace root relative to that root, any other as given
/// (resolve.rs FileRoot); `Location::caller().file()` and panic locations name the same path.
pub fn file_macro_path(path: &str) -> String {
    let root = ROOT.get_or_init(|| crate::zone_alloc::kept_with(|| crate::resolve::FileRoot::of(&crate::dirs::workspace_dir())));
    root.as_ref().and_then(|r| r.relative(path)).unwrap_or_else(|| path.to_string())
}

/// A workspace root's manifest: a `[workspace]` table, as a header, a `[workspace.<x>]`
/// sub-table or top-level dotted `workspace.<x> = ..` keys (the makepad root's spelling).
fn is_workspace_manifest(toml: &str) -> bool {
    let mut top = true;
    toml.lines().map(str::trim).any(|l| {
        if l.starts_with('[') {
            top = false;
            return l == "[workspace]" || l.starts_with("[workspace.");
        }
        top && l.strip_prefix("workspace").is_some_and(|r| r.trim_start().starts_with(['.', '=']))
    })
}

impl FileCtx {
    pub fn new(krate: &str, path: &str, module_path: &str, cfg: &CfgSet) -> FileCtx {
        let (manifest_dir, pkg_name, pkg_version, _ws) = crate_meta(path);
        let file_macro = file_macro_path(path);
        FileCtx {
            krate: krate.to_string(),
            path: path.to_string(),
            file_macro,
            module_path: module_path.to_string(),
            cfg: cfg.clone(),
            manifest_dir,
            pkg_name,
            pkg_version,
            line_origins: Default::default(),
            env: None,
            lines: std::cell::OnceCell::new(),
            continuations: std::cell::OnceCell::new(),
        }
    }

    /// The file's crate as graph node `env` (None: by its name, as `new` leaves it).
    pub fn with_env(mut self, env: Option<std::sync::Arc<crate::crates::CrateEnv>>) -> Self {
        self.env = env;
        self
    }

    fn crate_env(&self) -> Option<&crate::crates::CrateEnv> {
        self.env.as_deref()
    }

    fn continuations(&self, src: &[u8]) -> &Vec<u32> {
        self.continuations.get_or_init(|| continuation_bytes(src))
    }

    fn line_starts(&self, src: &[u8]) -> &Vec<u32> {
        self.lines.get_or_init(|| line_starts(src))
    }

    /// crate::lexer::line_col(src, pos) from the cached line starts
    pub(crate) fn byte_line_col(&self, src: &[u8], pos: u32) -> (usize, usize) {
        crate::lexer::line_col_at(self.line_starts(src), src.len(), pos)
    }
}

fn line_starts(src: &[u8]) -> Vec<u32> {
    let mut v = vec![0u32];
    for (i, &c) in src.iter().enumerate() {
        if c == b'\n' {
            v.push(i as u32 + 1);
        }
    }
    v
}

/// 1-based line and char column of byte `pos` in `src` (line starts `ls`).
fn line_col(src: &[u8], ls: &[u32], pos: u32) -> LineColumn {
    let pos = pos.min(src.len() as u32);
    let line = match ls.binary_search(&pos) {
        Ok(i) => i,
        Err(i) => i - 1,
    };
    let mut col = 1;
    for &b in &src[ls[line] as usize..pos as usize] {
        if b & 0xC0 != 0x80 {
            col += 1;
        }
    }
    LineColumn { line: line + 1, column: col }
}

// ---------------------------------------------------------------- byte payloads

/// Marker prefix of an `include_bytes!` literal whose bytes live in the payload table. The whole
/// marker is `\0relax-include:<key>:<path in hex>`: the key (content hash and length) names the
/// payload, the path names the file it was read from. The marker is part of the expansion text, so
/// it lives on in front images (a warm start's) while the table is per process: a key the table
/// does not hold is read again from its file (`payload_of`), checked against the key, and
/// registered.
pub const PAYLOAD_MARK: &str = "\\0relax-include:";

static PAYLOADS: relax_session::sync::Mutex<Option<crate::fxhash::HashMap<String, std::sync::Arc<Vec<u8>>>>> = relax_session::sync::Mutex::new(None);

/// The content part of a payload key: its hash and length (the same text whichever thread or order
/// includes it; files parse in parallel).
fn payload_base(data: &[u8]) -> String {
    use std::hash::Hasher;
    let mut h = crate::fxhash::FxHasher::default();
    h.write(data);
    format!("{:016x}{:x}", h.finish(), data.len())
}

/// Registers `data` (read from `path`) and returns the marker's text after PAYLOAD_MARK. The key is
/// disambiguated in the unlikely case two contents collide.
fn register_payload(path: &str, data: Vec<u8>) -> String {
    let base = payload_base(&data);
    let mut g = PAYLOADS.lock().unwrap();
    let p = g.get_or_insert_with(Default::default);
    let mut key = base.clone();
    let mut k = 0;
    loop {
        match p.get(&key) {
            // the same file included twice is one payload
            Some(x) if **x == data => break,
            Some(_) => {
                k += 1;
                key = format!("{}_{}", base, k);
            }
            None => {
                p.insert(key.clone(), std::sync::Arc::new(data));
                break;
            }
        }
    }
    let mut out = key;
    out.push(':');
    for b in path.as_bytes() {
        out.push_str(&format!("{:02x}", b));
    }
    out
}

/// The bytes of a payload marker (`\0relax-include:KEY:PATH` after unescaping), if `b` is one.
/// A marker always resolves: a key this generation has not registered (the marker came from a
/// front image) is read again from its file. A marker that resolves to nothing is an internal
/// error that names the key, never data (the marker text became a font's bytes once: 2026-10-21).
pub fn payload_of(b: &[u8]) -> Option<std::sync::Arc<Vec<u8>>> {
    let rest = b.strip_prefix(b"\0relax-include:")?;
    let marker = String::from_utf8_lossy(rest);
    let fail = |why: &str| -> ! { panic!("relax internal error: include_bytes! payload `{marker}`: {why}") };
    // a marker always has its key and path: a literal holding only the prefix is plain data (this
    // very function's, when the JIT checks relax-front)
    let (key, hex) = marker.split_once(':')?;
    if let Some(x) = PAYLOADS.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(key)) {
        return Some(x.clone());
    }
    let path = (0..hex.len() / 2).map(|i| u8::from_str_radix(hex.get(2 * i..2 * i + 2)?, 16).ok()).collect::<Option<Vec<u8>>>()
        .filter(|_| hex.len() % 2 == 0).and_then(|v| String::from_utf8(v).ok())
        .unwrap_or_else(|| fail("the source path is not hex-encoded UTF-8"));
    let data = crate::vfs::read(&path).unwrap_or_else(|e| fail(&format!("not registered, and `{path}` could not be read again: {e}")));
    if key.split('_').next() != Some(payload_base(&data).as_str()) {
        fail(&format!("not registered, and `{path}` changed since it was included"));
    }
    let mut g = PAYLOADS.lock().unwrap_or_else(|e| e.into_inner());
    let p = g.get_or_insert_with(Default::default);
    match p.get(key) {
        Some(x) if **x == data => Some(x.clone()),
        Some(_) => fail(&format!("not registered, and `{path}` collides with another payload's key")),
        None => {
            let x = std::sync::Arc::new(data);
            p.insert(key.to_string(), x.clone());
            Some(x)
        }
    }
}

// ---------------------------------------------------------------- the built-in table

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Builtin {
    None = 0,
    File,
    Line,
    Column,
    ModulePath,
    Env,
    OptionEnv,
    Stringify,
    Concat,
    IncludeStr,
    IncludeBytes,
    Include,
    /// bitflags 2.x `bitflags!` (bitflags_native.rs); only through `override_rules`
    Bitflags,
    /// std's `thread_local!` (thread_local_mac.rs)
    ThreadLocal,
    /// core's `cfg_select!` (rustc_builtin_macros cfg_select.rs)
    CfgSelect,
}

const TABLE: &[(&str, Builtin)] = &[
    ("file", Builtin::File),
    ("line", Builtin::Line),
    ("column", Builtin::Column),
    ("module_path", Builtin::ModulePath),
    ("env", Builtin::Env),
    ("option_env", Builtin::OptionEnv),
    ("stringify", Builtin::Stringify),
    ("concat", Builtin::Concat),
    ("include_str", Builtin::IncludeStr),
    ("include_bytes", Builtin::IncludeBytes),
    ("include", Builtin::Include),
    ("thread_local", Builtin::ThreadLocal),
    ("cfg_select", Builtin::CfgSelect),
];

/// Names of every built-in function-like macro (importing them is a no-op).
pub fn names() -> impl Iterator<Item = &'static str> {
    TABLE.iter().map(|x| x.0)
}


pub fn lookup(name: &str) -> Builtin {
    for (n, b) in TABLE {
        if *n == name {
            return *b;
        }
    }
    Builtin::None
}

/// A `macro_rules!` definition Relax replaces with a native expansion: the bitflags crate's
/// 2.x `bitflags!` (RELAX_NATIVE_BITFLAGS=0 keeps the crate's macro_rules, for A/B measurement).
pub fn override_rules(options: &crate::options::Options, d: crate::macros::MacroRef) -> crate::macros::MacroRef {
    // Match the implementation the native expander replaces. Version 1 declares a named
    // `bits` field and supplies implicit derives; substituting the 2.x tuple breaks its API.
    // Parsed transcribers also survive images, unlike cold-parse input tokens or source paths.
    let bitflags_v2 = || d.rules.arms().iter().any(|arm| d.rules.body(arm.body).windows(4).any(|nodes| {
        use crate::macros::TNode;
        let text = |t: &u32| d.rules.tok_text(*t);
        matches!(nodes, [TNode::Crate, TNode::Tok(path), TNode::Tok(helper), TNode::Tok(bang)]
            if text(path) == "::" && text(helper) == "__declare_public_bitflags" && text(bang) == "!")
    }));
    if d.name == "bitflags" && crate::crates::base_crate_name(&d.krate) == "bitflags" && options.native_bitflags && bitflags_v2() {
        crate::memo_local! {
            static BF: std::cell::OnceCell<crate::macros::MacroRef>;
        }
        return BF.with(|b| b.get_or_init(|| std::sync::Arc::new(crate::macros::MacroDef { name: "bitflags".to_string(), krate: "bitflags".to_string(), exported: true, rules: Default::default(), builtin: Builtin::Bitflags as u16, def_file: String::new(), def_pos: 0, scope_pos: None, def_mod: String::new(), edition: 0, input: None })).clone());
    }
    d
}

/// `MacroDef.builtin` ids at and above this are function-like proc macros run by the JIT host
/// (pmhost.rs index).
pub const HOSTED: u16 = 200;

/// Is `name` a built-in macro or one of the graph's proc macros (importing it is a no-op)?
pub fn is_macro_name(name: &str) -> bool {
    lookup(name) != Builtin::None || crate::macro_reg::bang_index(name).is_some() || crate::macro_reg::has_derive(name)
}

/// Built-ins that expand to items (an error there cannot stay with one fn).
pub fn is_item_level(id: u16) -> bool {
    if id >= HOSTED {
        return false;
    }
    matches!(from_id(id), Builtin::Include | Builtin::Bitflags | Builtin::ThreadLocal | Builtin::CfgSelect)
}

pub fn from_id(x: u16) -> Builtin {
    if x == Builtin::Bitflags as u16 {
        return Builtin::Bitflags;
    }
    for (_, b) in TABLE {
        if *b as u16 == x {
            return *b;
        }
    }
    Builtin::None
}

crate::memo_local! {
    static DEFS: std::cell::RefCell<Vec<Option<crate::macros::MacroRef>>>;
}

fn def_for_id(name: &str, id: u16) -> crate::macros::MacroRef {
    DEFS.with(|d| {
        let mut d = d.borrow_mut();
        let i = id as usize;
        if d.len() <= i {
            d.resize(i + 1, None);
        }
        if d[i].is_none() {
            d[i] = Some(std::sync::Arc::new(crate::macros::MacroDef { name: name.to_string(), krate: String::new(), exported: true, rules: Default::default(), builtin: id, def_file: String::new(), def_pos: 0, scope_pos: None, def_mod: String::new(), edition: 0, input: None }));
        }
        d[i].clone().unwrap()
    })
}

/// The macro definition standing for compiler built-in `name` (`TABLE` only, never a hosted proc macro).
pub fn builtin_macro_def(name: &str) -> Option<crate::macros::MacroRef> {
    match lookup(name) {
        Builtin::None => None,
        b => Some(def_for_id(name, b as u16)),
    }
}

/// The macro definition standing for built-in or hosted proc macro `name` as crate `krate` sees it.
pub fn macro_def_for(krate: &str, name: &str) -> Option<crate::macros::MacroRef> {
    let id = match lookup(name) {
        Builtin::None => match crate::macro_reg::bang_index_for(krate, name) {
            // (u16 ids: a big graph has more than the 56 function-like proc macros a u8 left)
            Some(i) if i < (u16::MAX - HOSTED) as usize => HOSTED + i as u16,
            _ => return None,
        },
        b => b as u16,
    };
    Some(def_for_id(name, id))
}

/// The macro definition standing for the hosted function-like proc macro with entry point `entry`.
pub fn hosted_macro_def(entry: &crate::macro_reg::Entry) -> Option<crate::macros::MacroRef> {
    let i = crate::macro_reg::bang_index_of(entry)?;
    (i < (u16::MAX - HOSTED) as usize).then(|| def_for_id(&entry.fname, HOSTED + i as u16))
}

/// The macro definition standing for built-in `name` (no arms; `builtin` set), if any.
pub fn macro_def(name: &str) -> Option<crate::macros::MacroRef> {
    macro_def_for("", name)
}

// ---------------------------------------------------------------- tokens -> proc_macro model

/// The parser's position space: the file's source, then expansion text past its end.
#[derive(Clone, Copy)]
pub struct Buf<'a> {
    pub src: &'a [u8],
    pub ext: SegRef<'a, u8>,
}

impl<'a> Buf<'a> {
    /// A source without expansion text.
    pub fn plain(src: &'a [u8]) -> Self { Self { src, ext: (&[][..]).into() } }
    pub fn get(&self, lo: u32, hi: u32) -> &'a [u8] {
        let base = self.src.len() as u32;
        if lo >= base {
            self.ext.slice((lo - base) as usize, ((hi - base) as usize).min(self.ext.len()))
        } else {
            &self.src[lo as usize..(hi as usize).min(self.src.len())]
        }
    }
}

fn is_punct_kind(k: T) -> bool {
    !matches!(
        k,
        T::Eof
            | T::Ident
            | T::RawBody
            | T::RawIdent
            | T::Lifetime
            | T::Int
            | T::Float
            | T::Str
            | T::ByteStr
            | T::CStr
            | T::RawStr
            | T::Char
            | T::Byte
            | T::OpenParen
            | T::CloseParen
            | T::OpenBracket
            | T::CloseBracket
            | T::OpenBrace
            | T::CloseBrace
    ) && !is_keyword(k)
}

fn is_keyword(k: T) -> bool {
    (k as u8) >= (T::KwAs as u8) && (k as u8) <= (T::KwTry as u8)
}

/// Tokens `toks[lo..hi]` (balanced) as a TokenStream. `None` on unbalanced delimiters.
pub fn to_stream(src: &[u8], toks: &[Tok], lo: usize, hi: usize, span_of: &dyn Fn(u32, u32) -> Span) -> Option<TokenStream> {
    to_stream_buf(Buf::plain(src), toks, lo, hi, span_of)
}

pub fn to_stream_buf(buf: Buf, toks: &(impl TokSeq + ?Sized), lo: usize, hi: usize, span_of: &dyn Fn(u32, u32) -> Span) -> Option<TokenStream> {
    let selected = toks.slice(lo, hi)?;
    let selected = &selected[..];
    let base = buf.src.len() as u32;
    if selected.iter().all(|t| t.hi <= base) {
        return crate::pm_tokens::from_toks(buf.src, selected, span_of).ok();
    }
    if selected.iter().all(|t| t.lo >= base) {
        // the expansion text the tokens spell, as one buffer from `at` (only the span the
        // tokens and their gaps cover is read)
        let nb = buf.ext.base.len() as u32;
        let (text, at) = if selected.iter().all(|t| t.lo - base >= nb) {
            (std::borrow::Cow::Borrowed(buf.ext.own), base + nb)
        } else if selected.iter().all(|t| t.hi - base <= nb) {
            (std::borrow::Cow::Borrowed(buf.ext.base), base)
        } else {
            let lo = selected.iter().map(|t| t.lo).min().unwrap_or(base);
            let hi = selected.iter().map(|t| t.hi).max().unwrap_or(base);
            (buf.ext.window((lo - base) as usize, (hi - base) as usize), lo)
        };
        let shifted: Vec<_> = selected.iter().map(|t| Tok { kind: t.kind, lo: t.lo - at, hi: t.hi - at }).collect();
        return crate::pm_tokens::from_toks(&text, &shifted, &|a,b| span_of(a + at,b + at)).ok();
    }
    // Macro transcription can mix the two backing buffers. Gather only the selected
    // spelling and real same-buffer gaps; the shared builder still owns tree formation.
    let mut text = Vec::new();
    let mut flat = Vec::new();
    let mut positions = Vec::new();
    for (i,t) in selected.iter().enumerate() {
        if t.kind == T::Eof { break; }
        if i > 0 {
            let prev = selected[i-1];
            if prev.hi < t.lo && (prev.hi >= base) == (t.lo >= base) {
                positions.push((text.len() as u32, prev.hi));
                text.extend_from_slice(buf.get(prev.hi,t.lo));
            } else if prev.hi != t.lo { text.push(b' '); }
        }
        let lo = text.len() as u32;
        positions.push((lo,t.lo));
        text.extend_from_slice(buf.get(t.lo,t.hi));
        flat.push(Tok { kind: t.kind, lo, hi: text.len() as u32 });
    }
    let original = |pos: u32, end: bool| {
        let i = positions.partition_point(|(p,_)| if end { *p < pos } else { *p <= pos });
        positions.get(i.saturating_sub(1)).map_or(pos, |(p,o)| o + pos - p)
    };
    crate::pm_tokens::from_toks(&text, &flat, &|a,b| span_of(original(a,false), original(b,true))).ok()
}

/// Source text that lexes back to the same tokens (for re-parsing an expansion).
pub fn render(ts: &TokenStream) -> String {
    let mut out = String::new();
    render_into(&ts.trees, &mut out);
    out
}

fn render_into(trees: &[TokenTree], out: &mut String) {
    for (i, t) in trees.iter().enumerate() {
        match t {
            TokenTree::Group(g) => {
                let (o, c) = match g.delimiter() {
                    Delimiter::Parenthesis => ('(', ')'),
                    Delimiter::Brace => ('{', '}'),
                    Delimiter::Bracket => ('[', ']'),
                    Delimiter::None => (' ', ' '),
                };
                out.push(o);
                render_into(&g.stream().trees, out);
                out.push(c);
            }
            TokenTree::Ident(id) => out.push_str(&id.to_string()),
            TokenTree::Literal(l) => out.push_str(&l.to_string()),
            TokenTree::Punct(p) => out.push(p.as_char()),
        }
        let glue = match (t, trees.get(i + 1)) {
            (_, None) => true,
            (TokenTree::Punct(p), Some(TokenTree::Punct(_))) => p.spacing() == Spacing::Joint,
            // lifetime `'a`, `$name`
            (TokenTree::Punct(p), Some(TokenTree::Ident(_))) => p.as_char() == '\'' || (p.as_char() == '$' && p.spacing() == Spacing::Joint),
            _ => false,
        };
        if !glue {
            out.push(' ');
        }
    }
}

// ---------------------------------------------------------------- stringify!

/// rustc's `stringify!`: tokens printed with source spacing (a space only where the source
/// had whitespace and rustc's `space_between` allows one).
fn stringify(buf: Buf, toks: &(impl TokSeq + ?Sized), lo: usize, hi: usize) -> String {
    stringify_o(buf, toks, lo, hi, Default::default(), u32::MAX)
}

/// stringify! with substituted fragment tokens' spacing taken from their source (rustc keeps a
/// fragment's tokens with their original spans and spacing): `origins` is Parser::tok_origin,
/// `src_len` the length of the file's own text.
fn stringify_o(buf: Buf, toks: &(impl TokSeq + ?Sized), lo: usize, hi: usize, origins: crate::origin_table::OSegRef<crate::origin_table::Maps>, src_len: u32) -> String {
    let orig = |mut pos: u32| -> Option<u32> {
        for _ in 0..32 {
            if pos < src_len {
                return Some(pos);
            }
            match origins.floor_exact(pos).map(|(_, r)| r) {
                Some((t, o, n)) if pos < t + n => pos = o + (pos - t),
                _ => return None,
            }
        }
        None
    };
    let mut out = String::new();
    let mut i = lo;
    while i < hi {
        let t = toks.at(i);
        let text = std::str::from_utf8(buf.get(t.lo, t.hi)).unwrap_or("?");
        // rustc_span `normalize_newlines`: the source rustc reads has no CRLF
        if text.contains('\r') {
            out.push_str(&text.replace("\r\n", "\n"));
        } else {
            out.push_str(text);
        }
        if i + 1 < hi {
            let n = toks.at(i + 1);
            // tokens that stand for source tokens: the source's spacing
            let ws = match (orig(t.lo), orig(n.lo)) {
                (Some(a), Some(b)) if b >= a => b > a + (t.hi - t.lo),
                _ => n.lo > t.hi,
            };
            let tt = buf.get(t.lo, t.hi);
            let nt = buf.get(n.lo, n.hi);
            let is_p = |k: T| is_punct_kind(k);
            let mut space = ws;
            // `.` + non-punct, `$` + ident, non-punct + `,` `;` `.`, ident + `(`, `#` + `[`
            if t.kind == T::Dot && !is_p(n.kind) {
                space = false;
            }
            if t.kind == T::Dollar && matches!(n.kind, T::Ident) {
                space = false;
            }
            if matches!(n.kind, T::Comma | T::Semi | T::Dot) && !is_p(t.kind) && !matches!(t.kind, T::OpenParen | T::OpenBracket | T::OpenBrace) {
                space = false;
            }
            if t.kind == T::Pound && n.kind == T::OpenBracket {
                space = false;
            }
            // IDENT|`fn`|`Self`|`pub` + `(`: `f(3)`, `fn(x: u8)`, `Self()`, `pub(crate)`; another
            // reserved word keeps a space it had (`let (a, b)`). The keyword kinds follow the
            // edition, as rustc's `is_reserved` does; the unused reserved words lex as idents.
            let glues_paren = match t.kind {
                T::RawIdent | T::KwFn | T::KwSelfType | T::KwPub => true,
                T::Ident => !matches!(text, "_" | "abstract" | "become" | "do" | "final" | "macro" | "override" | "priv" | "typeof" | "unsized" | "virtual"),
                _ => false,
            };
            if glues_paren && n.kind == T::OpenParen {
                space = false;
            }
            // paths print without spaces around `::` (a `$p:path` / `$t:ty` fragment is
            // pretty-printed by rustc: `std::option`)
            if t.kind == T::PathSep || n.kind == T::PathSep {
                space = false;
            }
            // rustc prints a brace group as `{ .. }`, other delimiters without inner spaces
            if t.kind == T::OpenBrace && n.kind != T::CloseBrace {
                space = true;
            }
            if n.kind == T::CloseBrace && t.kind != T::OpenBrace {
                space = true;
            }
            if matches!(t.kind, T::OpenParen | T::OpenBracket) || matches!(n.kind, T::CloseParen | T::CloseBracket) {
                space = false;
            }
            let _ = (tt, nt);
            if space {
                out.push(' ');
            }
        }
        i += 1;
    }
    out
}

// ---------------------------------------------------------------- expansion entry points

/// Authored position of a proc-macro input token. Substitutions retain their
/// fragment spans; literal tokens retain the recorded definition-body spans.
/// This does not change identifier hygiene or the call-site position of line!().
fn src_origin(p: &crate::parser::Parser, mut pos: u32) -> u32 {
    let base = p.src.len() as u32;
    for _ in 0..4096 {
        if pos < base {
            return pos;
        }
        match proc_token_origin(p, pos) {
            Some(origin) if origin != pos => pos = origin,
            _ => break,
        }
    }
    orig_pos(p, pos)
}

fn proc_token_origin(p: &crate::parser::Parser, pos: u32) -> Option<u32> {
    for origins in [&p.tok_origin, &p.body_origin] {
        if let Some((_, (t, o, n))) = origins.floor(pos) {
            if pos < t + n { return Some(o + (pos - t)); }
        }
    }
    None
}

/// Map the final byte of this token, rather than extending an unrelated earlier
/// fragment across intervening literal tokens in the expansion.
fn src_origin_end(p: &crate::parser::Parser, z: u32) -> Option<u32> {
    let o = src_origin(p, proc_token_origin(p, z.checked_sub(1)?)?);
    (o < p.src.len() as u32).then_some(o + 1)
}

fn orig_pos(p: &crate::parser::Parser, mut pos: u32) -> u32 {
    let base = p.src.len() as u32;
    for _ in 0..4096 {
        if pos < base {
            break;
        }
        match p.exp_map.iter().find(|x| pos >= x.0 && pos <= x.1) {
            Some(x) => pos = x.2,
            None => break,
        }
    }
    pos
}

/// Value of a string literal token's text (`"..."` or `r#"..."#`).
fn lit_str_value(text: &str) -> Option<String> {
    if text.starts_with('"') {
        Some(crate::lit::unescape_str(text))
    } else if text.starts_with('r') {
        let t = text.trim_start_matches('r');
        let h = t.len() - t.trim_start_matches('#').len();
        let t = &t[h..];
        Some(t.get(1..t.len().checked_sub(1 + h)?)?.to_string())
    } else {
        None
    }
}

/// Expands built-in `b` called with the tokens `toks[lo..hi]` (inside the delimiters);
/// `call_lo..call_hi` is the whole call. Returns the expansion's source text.
/// Expands built-in or hosted macro `id` called with the tokens `toks[lo..hi]` (inside the
/// delimiters); `call_lo..call_hi` is the whole call. Linked proc macros' output tokens are
/// passed on as tokens (no text round trip).
pub fn expand(p: &crate::parser::Parser, id: u16, lo: usize, hi: usize, call_lo: u32, call_hi: u32) -> Result<Expansion, String> {
    let _mem = crate::memstat::tag(crate::memstat::Tag::MacroOutput);
    let key = if id >= HOSTED && crate::macro_reg::reusable_bang((id - HOSTED) as usize) {
        crate::parse_work::key_tokens(p, &format!("hosted-bang-{id}"), call_lo, call_hi, lo..hi, item_location(p, call_lo))
    } else { None }; // env!, include_*! and line! must observe the current inputs
    if let Some(x) = crate::parse_work::get(&key) { return Ok(x); }
    if id >= HOSTED {
        let i = (id - HOSTED) as usize;
        let mut call_span = None;
        let ts = expand_pm_ts(p, true, lo, hi, call_lo, call_hi, |input, call| {
            call_span = Some(call);
            crate::macro_reg::run_bang_in(p.session, &p.krate, p.bctx.as_ref().and_then(|c| c.env.as_ref()), i, input, call)
        })?;
        let mut out = Expansion { text: String::new(), toks: Vec::new(), origins: Vec::new(), editions: Vec::new() };
        emit_tokens(&ts.trees, p.edition, &mut out, &mut Vec::new())?;
        if let Some(call) = call_span { mark_made(&mut out, 0, call, crate::macro_reg::bang_edition(i)); }
        crate::parse_work::put(key, &out);
        return Ok(out);
    }
    if from_id(id) == Builtin::Include {
        let (path, data) = include_input(p, lo, hi, call_lo, false)?;
        let text = String::from_utf8(data).map_err(|_| format!("`{}` is not UTF-8", path))?;
        let ctx = p.bctx.as_deref();
        let sources = p.sources.as_ref().ok_or("include! requires a source registry")?;
        let file = sources.register(&path, std::sync::Arc::from(text.as_bytes()))?;
        let mut toks = Vec::new();
        let lexed = if p.include_as_expr { crate::lexer::lex_keep_shebang(text.as_bytes(), p.edition, &mut toks) } else { crate::lexer::lex(text.as_bytes(), p.edition, &mut toks) };
        lexed.map_err(|e| format!("`{path}`: {}", e.msg))?;
        toks.retain(|t| t.kind != T::Eof);
        if in_out_dir(ctx, &path) && (p.include_as_expr || can_hold_place(text.as_bytes(), &toks)) { note_out_dir_value(ctx, p.late_flags(false)); }
        let mut origins = Vec::new();
        let mut origin = |lo, hi| origins.push(TokenOrigin { lo, hi, source: SourceSpan { file, lo, hi } });
        for t in &toks {
            // Proc macros split joint punctuation into smaller source ranges. Lifetimes
            // deliberately keep one full span for both the apostrophe and name, like rustc.
            if (T::Semi as u8..=T::LArrow as u8).contains(&(t.kind as u8)) {
                for (i, ch) in text[t.lo as usize..t.hi as usize].char_indices() {
                    origin(t.lo + i as u32, t.lo + (i + ch.len_utf8()) as u32);
                }
            } else {
                origin(t.lo, t.hi);
            }
        }
        return Ok(Expansion { text, toks, origins, editions: Vec::new() });
    }
    let g = expand_buf(p, id, lo, hi, call_lo, call_hi)?;
    if g.origins.is_empty() { return Ok(Expansion::from_buf(g)); }
    // tokens copied from the input (TokBuf::put_at) keep their source; the others are the call's
    // (an empty span: no hygiene of their own)
    let call = p.source_span(call_lo);
    let call = SourceSpan { hi: call.lo, ..call };
    let mut origins = Vec::with_capacity(g.toks.len());
    let mut at = g.origins.iter().peekable();
    for t in &g.toks {
        while at.peek().is_some_and(|o| o.0 < t.lo) { at.next(); }
        let source = match at.peek() {
            Some(&&(off, o, _)) if off == t.lo => { at.next(); p.source_span(o) }
            _ => call,
        };
        origins.push(TokenOrigin { lo: t.lo, hi: t.hi, source });
    }
    let mut x = Expansion::from_buf(g);
    x.origins = origins;
    Ok(x)
}

impl Expansion {
    /// Flatten a whole file or macro output with one spelling buffer and full token origins.
    pub fn from_stream(stream: &TokenStream, edition: u16) -> Result<Self, String> {
        let mut out = Self { text: String::new(), toks: Vec::new(), origins: Vec::new(), editions: Vec::new() };
        emit_tokens(&stream.trees, edition, &mut out, &mut Vec::new())?;
        Ok(out)
    }

    /// Tokens built by a built-in (no origins: the expansion maps to its call site).
    pub fn from_buf(g: TokBuf) -> Self {
        if crate::parser::verify_tokens() {
            g.verify("built-in macro");
        }
        Self { text: g.s, toks: g.toks, origins: Vec::new(), editions: Vec::new() }
    }
}

/// The file an include macro of source file `current` names by `rel`.
pub fn include_path(current: Option<&str>, rel: &str) -> String {
    let path = if std::path::Path::new(rel).is_absolute() {
        rel.to_string()
    } else if let Some(path) = current {
        format!("{}/{}", crate::program::dir_of(path), rel)
    } else { rel.to_string() };
    crate::vfs::normalize_path(&path)
}

static INCLUDE_SITES: relax_session::sync::Mutex<Option<crate::fxhash::HashMap<String, Vec<(u32, String)>>>> = relax_session::sync::Mutex::new(None);

/// Record an expanded include's authored file, byte offset and resolved path. An offset of
/// u32::MAX means the expansion has no call position in that file's own text.
/// Warm stores replay the same records when they take an image without expanding its calls.
pub fn note_include_site(includer: &str, at: u32, path: &str) {
    let mut sites = INCLUDE_SITES.lock().unwrap();
    let sites = sites.get_or_insert_with(Default::default).entry(includer.to_string()).or_default();
    let site = (at, path.to_string());
    if let Err(i) = sites.binary_search(&site) { sites.insert(i, site); }
}

/// The resolved include paths recorded for one authored file, sorted by byte offset and path.
pub fn include_sites(includer: &str) -> Vec<(u32, String)> {
    INCLUDE_SITES.lock().unwrap().as_ref().and_then(|m| m.get(includer).cloned()).unwrap_or_default()
}

/// A snapshot for the late-input ledger: only expansion records, never inferred includers.
pub fn recorded_include_sites() -> Vec<(String, Vec<(u32, String)>)> {
    INCLUDE_SITES.lock().unwrap().as_ref().map(|m| m.iter().map(|(p, s)| (p.clone(), s.clone())).collect()).unwrap_or_default()
}

/// The paths (as written) of the `include!("..")` / `include_str!("..")` / `include_bytes!("..")`
/// calls among token texts: a plain or raw string literal argument, or `concat!` of such literals
/// (another computed one, `env!(..)`, is not seen).
pub fn include_literals<'a>(texts: &[&'a [u8]]) -> Vec<String> {
    let lit = |lit: &[u8]| -> Option<String> {
        let body = if let Some(raw) = lit.strip_prefix(b"r") {
            let hashes = raw.iter().take_while(|&&c| c == b'#').count();
            raw.get(hashes + 1..raw.len().saturating_sub(hashes + 1))
        } else if lit.first() == Some(&b'"') && !lit.contains(&b'\\') {
            lit.get(1..lit.len().saturating_sub(1))
        } else { None };
        body.and_then(|b| std::str::from_utf8(b).ok()).map(str::to_string)
    };
    let mut out = Vec::new();
    for (i, w) in texts.windows(3).enumerate() {
        if !matches!(w[0], b"include" | b"include_str" | b"include_bytes") || w[1] != b"!" || w[2] != b"(" { continue; }
        let at = |k: usize| texts.get(i + k).copied().unwrap_or(b"");
        if at(4) == b")" {
            if let Some(s) = lit(at(3)) { out.push(s); }
            continue;
        }
        // `concat!` of literals (a macro's `include_str!(concat!($dir, $name))`, expanded)
        if at(3) != b"concat" || at(4) != b"!" || at(5) != b"(" { continue; }
        let (mut s, mut k, mut ok) = (String::new(), 6, false);
        while let Some(part) = lit(at(k)) {
            s.push_str(&part);
            k += 1;
            if at(k) == b"," { k += 1; }
            if at(k) == b")" && at(k + 1) == b")" { ok = true; break; }
        }
        if ok { out.push(s); }
    }
    out
}

thread_local! {
    /// An include macro's path is being evaluated: what it reads names a file, and reaches no code.
    static INCLUDE_PATH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Evaluates (part of) an include macro's path.
pub(crate) fn naming_a_file<R>(f: impl FnOnce() -> R) -> R {
    struct Outer(bool); // put back on an unwind too: a caught one leaves the thread in use
    impl Drop for Outer {
        fn drop(&mut self) { INCLUDE_PATH.with(|c| c.set(self.0)); }
    }
    let _outer = Outer(INCLUDE_PATH.with(|c| c.replace(true)));
    f()
}

fn note_out_dir_value(ctx: Option<&FileCtx>, flags: u8) {
    crate::crates::note_out_dir_value(ctx.and_then(FileCtx::crate_env), ctx.map_or("", |c| c.krate.as_str()), flags);
}

/// Whether `path` lies in the `OUT_DIR` of the crate `ctx` is of.
fn in_out_dir(ctx: Option<&FileCtx>, path: &str) -> bool {
    env_value_inner(ctx, "OUT_DIR").is_some_and(|dir| crate::vfs::relative_path(path, &dir).is_some())
}

/// Whether code made from a source text can hold its file's path (`file!()`, the `Location` of a
/// call or of a checked operator). Not when it only declares types, constants and statics whose
/// values are literals, paths, references, arrays and struct literals: any other token says it can.
/// A call says so whatever it names, since a crate can have its own `Some`; so do `<` and `>`,
/// which compare as well as they enclose generics.
fn can_hold_place(src: &[u8], toks: &[Tok]) -> bool {
    let text = |t: &Tok| &src[t.lo as usize..t.hi as usize];
    let mut i = 0;
    while let Some(t) = toks.get(i) {
        let before = i.checked_sub(1).map(|i| &toks[i]);
        let next = toks.get(i + 1).map(|t| t.kind);
        // what a call, an index or a binary operator follows
        let operand = before.is_some_and(|b| matches!(b.kind, T::Ident | T::RawIdent | T::Int | T::Float | T::Str | T::ByteStr | T::CStr
            | T::RawStr | T::Char | T::Byte | T::KwTrue | T::KwFalse | T::CloseParen | T::CloseBracket | T::CloseBrace));
        match t.kind {
            T::Ident | T::RawIdent | T::Lifetime | T::Int | T::Float | T::Str | T::ByteStr | T::CStr | T::RawStr | T::Char | T::Byte
            | T::KwConst | T::KwCrate | T::KwEnum | T::KwFalse | T::KwMut | T::KwPub | T::KwStatic | T::KwStruct | T::KwSuper
            | T::KwTrue | T::KwType | T::KwUse | T::CloseParen | T::CloseBracket | T::OpenBrace | T::CloseBrace | T::Semi | T::Comma
            | T::Colon | T::PathSep | T::Eq => {}
            T::OpenParen | T::OpenBracket | T::And if !operand => {}
            T::Minus if !operand && matches!(next, Some(T::Int | T::Float)) => {}
            T::Star if !operand && matches!(next, Some(T::KwConst | T::KwMut)) => {}
            T::Pound => {
                i += 1 + (next == Some(T::Not)) as usize;
                if toks.get(i).map(|t| t.kind) != Some(T::OpenBracket) || toks.get(i + 2).map(|t| t.kind) == Some(T::PathSep)
                    || !toks.get(i + 1).is_some_and(|t| matches!(text(t), b"allow" | b"doc" | b"cfg" | b"repr" | b"non_exhaustive" | b"deprecated")) { return true; }
                let mut depth = 0;
                loop {
                    match toks.get(i).map(|t| t.kind) {
                        Some(T::OpenBracket) => depth += 1,
                        Some(T::CloseBracket) => { depth -= 1; if depth == 0 { break; } }
                        Some(_) => {}
                        None => return true,
                    }
                    i += 1;
                }
            }
            _ => return true,
        }
        i += 1;
    }
    false
}

/// Resolve nested includes relative to the file that authored the invocation, recording the
/// resolved path and its authored position for reloads (source_span follows token origins).
/// `literal`: include_str! / include_bytes! (Parser::late_flags).
fn include_input(p: &crate::parser::Parser, lo: usize, hi: usize, call_lo: u32, literal: bool) -> Result<(String, Vec<u8>), String> {
    let args = naming_a_file(|| lit_args(p, lo, hi))?;
    let rel = args.first().ok_or("include! takes a path")?;
    let source = p.source_span(call_lo);
    let authored = if source.file != 0 {
        Some(p.sources.as_ref().ok_or("include! requires a source registry")?.get(source.file)?)
    } else { None };
    let current = authored.as_ref().map(|s| s.path.as_str()).or_else(|| p.bctx.as_ref().map(|c| c.path.as_str()));
    let path = include_path(current, rel);
    if let Some(current) = current {
        let text = authored.as_ref().map_or(p.src, |s| &s.src);
        // source_span follows token origins and expansion calls into authored text. An
        // empty or out-of-source span has no authored position: keep only the file then.
        let at = if source.lo < source.hi && source.hi as usize <= text.len() {
            source.lo
        } else { u32::MAX };
        note_include_site(current, at, &path);
    }
    let data = match p.sources.as_ref().map_or(Ok(None), |s| s.replayed(&path))? {
        Some(pinned) => pinned.to_vec(),
        None => crate::vfs::read(&path).map_err(|e| format!("couldn't read `{}`: {}", path, e))?,
    };
    let ctx = p.bctx.as_deref();
    crate::crates::note_late_input_in(ctx.and_then(FileCtx::crate_env), ctx.map_or("", |c| c.krate.as_str()), crate::sip::LATE_FILE | p.late_flags(literal), &path, Some(&data));
    Ok((path, data))
}

fn expand_buf(p: &crate::parser::Parser, id: u16, lo: usize, hi: usize, call_lo: u32, call_hi: u32) -> Result<TokBuf, String> {
    let b = from_id(id);
    let one = |kind: T, text: &str| { let mut g = TokBuf::new(p.edition); g.put(kind, text); g };
    let one_str = |text: &str| { let mut g = TokBuf::new(p.edition); g.str_lit(text); g };
    let buf = Buf { src: p.src, ext: p.ext.view() };
    let toks = &p.toks;
    let ctx = p.bctx.as_deref();
    match b {
        Builtin::File => {
            let source = p.source_span(call_lo);
            if source.file != 0 {
                if let Some(sources) = &p.sources {
                    let path = &sources.get(source.file)?.path;
                    if in_out_dir(ctx, path) { note_out_dir_value(ctx, p.late_flags(true)); }
                    return Ok(one_str(&file_macro_path(path)));
                }
            }
            let f = match ctx {
                Some(c) => c.file_macro.clone(),
                None => String::new(),
            };
            return Ok(one_str(&f));
        }
        Builtin::Line | Builtin::Column => {
            if let Some(span) = p.input_span(call_lo, call_hi) {
                let value = if b == Builtin::Line { span.start.line } else { span.start.column };
                return Ok(one(T::Int, &format!("{}u32", value)));
            }
            let pos = orig_pos(p, call_lo);
            let lc = match ctx {
                Some(c) => {
                    let ls = c.line_starts(p.src);
                    let lc = line_col(p.src, ls, pos);
                    let (line, column) = c.line_origins.locate(pos, (lc.line, lc.column), |q| line_col(p.src, ls, q).line);
                    LineColumn { line, column }
                }
                None => line_col(p.src, &line_starts(p.src), pos),
            };
            return Ok(one(T::Int, &if b == Builtin::Line { format!("{}u32", lc.line) } else { format!("{}u32", lc.column) }));
        }
        Builtin::ModulePath => {
            // the package's crate name first, also for a crate renamed to tell two versions of it
            // apart (crates.rs disambiguate_multi_version_crates; the module keys keep that name)
            let mut m = match ctx {
                Some(c) => match c.module_path.split_once("::") {
                    Some((head, rest)) => format!("{}::{}", crate::crates::base_crate_name(head), rest),
                    None => crate::crates::base_crate_name(&c.module_path).to_string(),
                },
                None => crate::crates::base_crate_name(&p.krate).to_string(),
            };
            for s in &p.mod_stack {
                m.push_str("::");
                m.push_str(s);
            }
            return Ok(one_str(&m));
        }
        Builtin::Stringify => {
            // rustc's token printer omits invisible delimiters around forwarded
            // expressions. Keep authored parentheses, including those inside an
            // invisible group; only the transcriber's matching pair disappears.
            if !p.synth_parens.is_empty() {
                let mut visible = Vec::new();
                let mut groups = Vec::new();
                for i in lo..hi {
                    let t = toks.at(i);
                    let invisible = match t.kind {
                        T::OpenParen | T::OpenBracket | T::OpenBrace => {
                            let invisible = p.synth_parens.contains(&{ t.lo });
                            groups.push(invisible);
                            invisible
                        }
                        T::CloseParen | T::CloseBracket | T::CloseBrace => groups.pop().unwrap_or(false),
                        _ => false,
                    };
                    if !invisible { visible.push(t); }
                }
                return Ok(one_str(&stringify_o(buf, &visible, 0, visible.len(), p.tok_origin.view(), p.src.len() as u32)));
            }
            return Ok(one_str(&stringify_o(buf, toks, lo, hi, p.tok_origin.view(), p.src.len() as u32)));
        }
        Builtin::Env | Builtin::OptionEnv => {
            // rustc_builtin_macros env.rs: `option_env!` takes one string literal, `env!` one or two
            let mut args = Vec::new();
            let runs = split_commas(&p.toks, lo, hi);
            if b == Builtin::OptionEnv && runs.len() > 1 {
                return Err("option_env! takes 1 argument".to_string());
            }
            if b == Builtin::Env && runs.len() > 2 {
                return Err("env! takes 1 or 2 arguments".to_string());
            }
            for (a, z) in runs {
                let (v, is_str) = eval_lit(p, a, z)?;
                if !is_str { return Err("argument must be a string literal".to_string()); }
                args.push(v);
            }
            let name = args.first().cloned().ok_or_else(|| "env! takes a variable name -- env!(\"NAME\")".to_string())?;
            let v = env_value(ctx, &name, p.late_flags(true));
            if name == "OUT_DIR" && v.is_some() && !INCLUDE_PATH.with(|c| c.get()) { note_out_dir_value(ctx, p.late_flags(true)); }
            return if b == Builtin::OptionEnv {
                let mut g = TokBuf::new(p.edition);
                match v {
                    Some(s) => tg!(&mut g; :: core :: option :: Option :: Some (#str_lit(&s))),
                    None => tg!(&mut g; :: core :: option :: Option :: None :: < & 'static str >),
                }
                Ok(g)
            } else {
                match v {
                    Some(s) => Ok(one_str(&s)),
                    None => Err(match args.get(1) {
                        Some(m) => m.clone(),
                        None => format!("environment variable `{}` not defined at compile time -- set it before running {tool} run", name, tool = crate::tool_name()),
                    }),
                }
            };
        }
        Builtin::Concat => {
            let parts = concat_args(p, lo, hi)?;
            return Ok(one_str(&parts.concat()));
        }
        Builtin::ThreadLocal => {
            let mut v: Vec<(T, &[u8], u32)> = Vec::new();
            for i in lo..hi {
                let t = p.toks.at(i);
                v.push((t.kind, p.tok_text(t), t.lo));
            }
            return crate::thread_local_mac::expand(&v, p.edition);
        }
        Builtin::CfgSelect => {
            // `pred => { tokens }` / `pred => expr,` arms: the first true predicate (`_` is
            // always true) emits its right-hand side, braces stripped (rustc cfg_select.rs
            // parse_delimited_token_tree)
            let ctx = ctx.ok_or_else(|| "cfg_select! needs a crate".to_string())?;
            let view = crate::parser::lazy_bodies::TokView::new(p.src, &p.toks, &p.ext);
            let src = view.src();
            let kind = |i: usize| toks.at(i).kind;
            let mut i = lo;
            let mut selected: Option<TokBuf> = None;
            p.cfg_select_rest.borrow_mut().clear();
            while i < hi {
                let pred_lo = i;
                while i < hi && kind(i) != T::FatArrow {
                    i += 1;
                }
                if i >= hi {
                    return Err("expected `=>` after a cfg_select! predicate".to_string());
                }
                let pred_hi = i;
                i += 1;
                let (body_lo, body_hi);
                if i < hi && kind(i) == T::OpenBrace {
                    let mut depth = 0;
                    let open = i;
                    while i < hi {
                        match kind(i) {
                            T::OpenParen | T::OpenBracket | T::OpenBrace => depth += 1,
                            T::CloseParen | T::CloseBracket | T::CloseBrace => {
                                depth -= 1;
                                if depth == 0 {
                                    break;
                                }
                            }
                            _ => {}
                        }
                        i += 1;
                    }
                    if i >= hi {
                        return Err("unbalanced braces in a cfg_select! arm".to_string());
                    }
                    body_lo = open + 1;
                    body_hi = i;
                    i += 1;
                } else {
                    body_lo = i;
                    // the parser measured the expression (parser.rs cfg_select_arm_ends): a comma
                    // inside it is not the arm's end. Not measured: up to the first comma.
                    let measured = p.cfg_select_ends.borrow().iter().find(|e| e.0 == body_lo).map(|e| e.1);
                    if let Some(end) = measured {
                        i = end;
                    } else {
                        let mut depth = 0;
                        while i < hi {
                            match kind(i) {
                                T::OpenParen | T::OpenBracket | T::OpenBrace => depth += 1,
                                T::CloseParen | T::CloseBracket | T::CloseBrace => depth -= 1,
                                T::Comma if depth == 0 => break,
                                _ => {}
                            }
                            i += 1;
                        }
                    }
                    body_hi = i;
                }
                if i < hi && kind(i) == T::Comma {
                    i += 1;
                }
                let wildcard = pred_hi == pred_lo + 1 && buf.get(toks.at(pred_lo).lo, toks.at(pred_lo).hi) == b"_";
                if selected.is_none() && (wildcard || crate::cfg::eval_tokens(src, pred_lo, pred_hi, &ctx.cfg)) {
                    let mut g = TokBuf::new(p.edition);
                    p.copy_toks(&mut g, body_lo, body_hi);
                    selected = Some(g);
                } else {
                    // rustc cfg_select.rs `CfgSelectResult`: the branches not chosen are parsed too (their errors count)
                    p.cfg_select_rest.borrow_mut().push((body_lo, body_hi));
                }
            }
            if let Some(g) = selected {
                return Ok(g);
            }
            return Err("none of the predicates in this `cfg_select` evaluated to true".to_string());
        }
        Builtin::IncludeStr | Builtin::IncludeBytes => {
            let (path, data) = include_input(p, lo, hi, call_lo, true)?;
            return if b == Builtin::IncludeStr {
                let s = String::from_utf8(data).map_err(|_| format!("`{}` wasn't a utf-8 file", path))?;
                Ok(one_str(&s))
            } else {
                // the bytes travel as a payload behind a short marker literal (escaping a
                // font into `b"\x.."` text and lexing / unescaping it again cost ~4 bytes of
                // work per byte, three times): lower::unescape_bytes resolves the marker
                Ok(one(T::ByteStr, &format!("b\"{}{}\"", PAYLOAD_MARK, register_payload(&path, data))))
            };
        }
        _ => {}
    }
    // native bitflags!
    let span_of = |a: u32, z: u32| Span { file: 0, lo: a, hi: z, start: LineColumn { line: 1, column: 1 }, end: LineColumn { line: 1, column: 1 } };
    let input = to_stream_buf(buf, toks, lo, hi, &span_of).ok_or_else(|| "unbalanced delimiters in macro input".to_string())?;
    if b == Builtin::Bitflags {
        return crate::bitflags_native::expand(&input, crate::crates::base_crate_name(&p.krate) == "bitflags", p.bctx.as_ref().map(|x| &x.cfg), p.edition);
    }
    let _ = (call_lo, call_hi);
    Err("not a built-in macro".to_string())
}

/// Indexed character columns: count UTF-8 continuation bytes, rather than scanning
/// the entire line prefix at every endpoint (generated lines can be very long).
fn continuation_bytes(src: &[u8]) -> Vec<u32> {
    src.iter().enumerate().filter_map(|(i, b)| (b & 0xc0 == 0x80).then_some(i as u32)).collect()
}

#[derive(Default, Clone, Copy)]
struct ColumnCursor {
    line: usize,
    line_cs: usize,
    pos: u32,
    cs: usize,
}

fn indexed_line_col(src: &[u8], ls: &[u32], cs: &[u32], cursor: &std::cell::Cell<ColumnCursor>, pos: u32) -> LineColumn {
    let pos = pos.min(src.len() as u32);
    let mut c = cursor.get();
    // Adjacent endpoints usually stay on the same line. Group spans revisit their
    // opening position, so jumps in either direction must retain indexed fallback.
    if pos < ls[c.line] || ls.get(c.line + 1).is_some_and(|&next| pos >= next) {
        c.line = ls.partition_point(|&x| x <= pos) - 1;
        c.line_cs = cs.partition_point(|&x| x < ls[c.line]);
    }
    if pos >= c.pos && pos - c.pos <= 256 {
        while cs.get(c.cs).is_some_and(|&x| x < pos) { c.cs += 1; }
    } else {
        c.cs = cs.partition_point(|&x| x < pos);
    }
    c.pos = pos;
    cursor.set(c);
    LineColumn { line: c.line + 1, column: (pos - ls[c.line]) as usize + 1 - (c.cs - c.line_cs) }
}

/// Retain the old, independent line-prefix implementation as the span oracle.
/// This also measures the individual suspects without clock reads per token.
fn legacy_pm_input(p: &crate::parser::Parser, span_needed: bool, lo: usize, hi: usize, call_lo: u32, call_hi: u32, profile: bool) -> (TokenStream, Span) {
    let started = std::time::Instant::now();
    let src = p.src;
    let ext_view = p.ext.view();
    let ext_c = ext_view.contiguous();
    let ext: &[u8] = &ext_c;
    let ls = line_starts(src);
    let ext_ls = line_starts(ext);
    let indexes = started.elapsed();
    let queries = std::cell::RefCell::new(Vec::new());
    let span_of = |a: u32, z: u32| {
        if profile { queries.borrow_mut().push((a, z)); }
        if let Some(span) = p.input_span(a, z) { return span; }
        if !span_needed { return Span { lo: a, hi: z, ..Span::DUMMY }; }
        let base = src.len() as u32;
        if a >= base {
            let o = src_origin(p, a);
            if o < base {
                let e = src_origin_end(p, z).unwrap_or(o).min(base);
                return Span { file: 0, lo: a, hi: z, start: line_col(src, &ls, o), end: line_col(src, &ls, e) };
            }
            Span { file: 0, lo: a, hi: z, start: line_col(ext, &ext_ls, a - base), end: line_col(ext, &ext_ls, z.saturating_sub(base)) }
        } else {
            Span { file: 0, lo: a, hi: z, start: line_col(src, &ls, a), end: line_col(src, &ls, z.min(base)) }
        }
    };
    let input = to_stream_buf(Buf { src, ext: ext_view }, &p.toks, lo, hi, &span_of).expect("legacy macro input");
    let call = span_of(call_lo, call_hi);
    let total = started.elapsed();
    if profile {
        let started = std::time::Instant::now();
        let base = src.len() as u32;
        let mut generated = 0;
        let positions: Vec<_> = queries.into_inner().into_iter().map(|(a, z)| {
            if a >= base {
                generated += 1;
                let o = src_origin(p, a);
                if o < base { (false, o, src_origin_end(p, z).unwrap_or(o).min(base)) }
                else { (true, a - base, z.saturating_sub(base)) }
            } else { (false, a, z.min(base)) }
        }).collect();
        let origins = started.elapsed();
        let started = std::time::Instant::now();
        for &(ext_pos, a, z) in &positions {
            let (text, lines) = if ext_pos { (&ext[..], &ext_ls) } else { (src, &ls) };
            std::hint::black_box((line_col(text, lines, a), line_col(text, lines, z)));
        }
        let columns = started.elapsed();
        let started = std::time::Instant::now();
        std::hint::black_box(to_stream_buf(Buf { src, ext: ext_view }, &p.toks, lo, hi, &|_, _| Span::DUMMY));
        let stream = started.elapsed();
        eprintln!("input-profile: src={} ext={} expansions={} origins={} spans={} generated={} legacy={:.3} indexes={:.3} origins={:.3} line_col={:.3} stream_no_spans={:.3} ms",
            src.len(), ext.len(), p.exp_map.len(), p.tok_origin.len(), positions.len(), generated,
            total.as_secs_f64()*1000., indexes.as_secs_f64()*1000., origins.as_secs_f64()*1000., columns.as_secs_f64()*1000., stream.as_secs_f64()*1000.);
    }
    (input, call)
}

fn verify_pm_spans(actual: &TokenStream, expected: &TokenStream) {
    assert_eq!(actual.trees.len(), expected.trees.len(), "macro input token count");
    for (a, b) in actual.trees.iter().zip(&expected.trees) {
        assert_eq!(std::mem::discriminant(a), std::mem::discriminant(b));
        assert_eq!(a.span(), b.span(), "macro input span (lo, hi, start, end)");
        if let (TokenTree::Group(a), TokenTree::Group(b)) = (a, b) {
            verify_pm_spans(&a.stream, &b.stream);
        }
    }
}

/// RELAX_PARSE_VERIFY=1: what a parse reuses or streams is made again the plain way and must be
/// identical. Read once, as the two below: each file and macro call asks, on every worker.
pub(crate) fn parse_verify() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("RELAX_PARSE_VERIFY").as_deref() == Ok("1"))
}

/// RELAX_PARSE_INPUT_PROFILE=1: times the plain way of making a macro call's input.
fn parse_input_profile() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("RELAX_PARSE_INPUT_PROFILE").as_deref() == Ok("1"))
}

/// RELAX_REUSE_VERIFY, set to anything: every reused derive or attribute expansion is recomputed.
fn reuse_verify() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_REUSE_VERIFY").is_some())
}

/// A function-like proc macro's output tokens for the call `toks[lo..hi]` (`run`: the JIT
/// host); `span_needed`: the input's spans carry line/column.
fn expand_pm_ts(p: &crate::parser::Parser, span_needed: bool, lo: usize, hi: usize, call_lo: u32, call_hi: u32, run: impl FnOnce(TokenStream, Span) -> Result<TokenStream, String>) -> Result<TokenStream, String> {
    let input_timer = crate::parse_work::time(7);
    let index_timer = crate::parse_work::time(8);
    let buf = Buf { src: p.src, ext: p.ext.view() };
    let ctx = p.bctx.as_deref();
    let ls_own;
    let ls: &[u32] = if span_needed {
        match ctx {
            Some(c) => c.line_starts(p.src),
            None => {
                ls_own = line_starts(p.src);
                &ls_own
            }
        }
    } else {
        &[]
    };
    let src: &[u8] = p.src;
    let cs_own;
    let cs: &[u32] = if span_needed {
        match ctx {
            Some(c) => c.continuations(src),
            None => {
                cs_own = continuation_bytes(src);
                &cs_own
            }
        }
    } else { &[] };
    // Most calls use source tokens, or expansions mapped back to source. Do not
    // scan the accumulated expansion buffer unless an unmapped token needs it.
    let ext_index = std::cell::OnceCell::new();
    let src_cursor = std::cell::Cell::new(ColumnCursor::default());
    let ext_cursor = std::cell::Cell::new(ColumnCursor::default());
    drop(index_timer);
    let stream_timer = crate::parse_work::time(9);
    let span_of = |a: u32, z: u32| -> Span {
        if let Some(span) = p.input_span(a, z) { return span; }
        if !span_needed {
            return Span { file: 0, lo: a, hi: z, start: LineColumn { line: 1, column: 1 }, end: LineColumn { line: 1, column: 1 } };
        }
        let base = src.len() as u32;
        if a >= base {
            // a token a macro_rules expansion substituted from a fragment keeps the fragment
            // token's position (rustc: substituted tokens keep their spans); other expansion
            // tokens are placed at the outermost call site (like `line!()`)
            let o = src_origin(p, a);
            if o < base {
                // the end: after the last substituted token before `z` (a verbatim copy)
                let e = src_origin_end(p, z).unwrap_or(o).min(base);
                return Span { file: 0, lo: a, hi: z, start: indexed_line_col(src, ls, cs, &src_cursor, o), end: indexed_line_col(src, ls, cs, &src_cursor, e) };
            }
            let (ext, ext_ls, ext_cs) = ext_index.get_or_init(|| {
                let ext = p.ext.view().contiguous();
                let (ls, cs) = (line_starts(&ext), continuation_bytes(&ext));
                (ext, ls, cs)
            });
            Span { file: 0, lo: a, hi: z, start: indexed_line_col(ext, ext_ls, ext_cs, &ext_cursor, a - base), end: indexed_line_col(ext, ext_ls, ext_cs, &ext_cursor, z.saturating_sub(base)) }
        } else {
            Span { file: 0, lo: a, hi: z, start: indexed_line_col(src, ls, cs, &src_cursor, a), end: indexed_line_col(src, ls, cs, &src_cursor, z.min(base)) }
        }
    };
    let mut input = to_stream_buf(buf, &p.toks, lo, hi, &span_of).ok_or_else(|| "unbalanced delimiters in macro input".to_string())?;
    let call = span_of(call_lo, call_hi);
    drop(stream_timer);
    drop(input_timer);
    let (verify, profile) = (parse_verify(), parse_input_profile());
    if verify || profile {
        let (expected, expected_call) = legacy_pm_input(p, span_needed, lo, hi, call_lo, call_hi, profile);
        verify_pm_spans(&input, &expected);
        assert_eq!(call, expected_call, "macro call span");
    }
    // rustc hands a proc macro a fragment a macro_rules arm forwards in an invisible group
    // (proc_macro bridge: `OpenInvisible(MetaVar(..))` .. `CloseInvisible` becomes
    // `Group(Delimiter::None)`), and syn reads through one (`Expr::Group`). The parentheses the
    // transcriber wrote around a forwarded expression (synth_parens) stand for that group. As real
    // parentheses, sqlx's expand_query! refused `("sql" + "sql")` for its `source` ("expected
    // string literal") and kept the cast of `(x as _)`, whose `_` it looks for in an `Expr::Group`.
    // A group the macro hands back as it came (its span) stays one group, as under rustc, where it
    // keeps its macro_rules origin: `same!($e * 2)` of `1 + 1` is 4. A macro's own invisible group
    // reads as its tokens (rustc_ast token.rs InvisibleOrigin::ProcMacro; emit_tokens).
    if !p.frag_groups.is_empty() || !p.meta_frags.is_empty() {
        group_fragments(&mut input.trees, &p.frag_groups, &p.meta_frags, None);
    }
    if p.synth_parens.is_empty() {
        return run(input, call);
    }
    regroup(&mut input.trees, &p.synth_parens, Delimiter::Parenthesis, Delimiter::None);
    let mut output = run(input, call)?;
    regroup(&mut output.trees, &p.synth_parens, Delimiter::None, Delimiter::Parenthesis);
    Ok(output)
}

/// rustc hands a proc macro every fragment a macro_rules arm forwards in an invisible group,
/// whatever its length, but an `ident`, a `lifetime` and a `tt` (rustc_expand mbe/transcribe.rs
/// transcribe_pnr: `MetaVarKind`'s invisible delimiters): `$e:expr` of `"b"` is
/// `Group(None, "b")`. const_format's `formatcp!` reads each argument as one
/// (`parse_unwrap_group` takes the next tree as the group; a bare `"b"` was taken and the `,`
/// after it became the argument). The fragments of `trees` with a token range (`frag_groups`: a
/// type, a path, a block, ...) and the one-token expressions and literals (`meta_frags`) become
/// invisible groups; an expression of several tokens is one already (`regroup`). `inside`: the
/// fragment whose group `trees` is, which it starts.
fn group_fragments(trees: &mut Vec<TokenTree>, ranges: &crate::fxhash::HashMap<u32, u32>, one_token: &crate::fxhash::HashMap<u32, &'static str>, inside: Option<u32>) {
    let mut i = 0;
    while i < trees.len() {
        let first = trees[i].span();
        let end = if i == 0 && inside == Some(first.lo) {
            None
        } else {
            ranges.get(&first.lo).copied().or_else(|| one_token.contains_key(&first.lo).then_some(first.hi))
        };
        // the trees from this one to the one the fragment ends with
        match end.and_then(|end| (i..trees.len()).find(|&j| trees[j].span().hi == end)) {
            Some(last) => {
                let inner: Vec<TokenTree> = trees.drain(i..=last).collect();
                let stop = inner.last().map_or(first, TokenTree::span);
                let span = Span { hi: stop.hi, end: stop.end, ..first };
                let mut group = Group { delim: Delimiter::None, stream: TokenStream { trees: inner }, span };
                group_fragments(&mut group.stream.trees, ranges, one_token, Some(first.lo));
                trees.insert(i, TokenTree::Group(group));
            }
            None => {
                if let TokenTree::Group(g) = &mut trees[i] {
                    group_fragments(&mut g.stream.trees, ranges, one_token, None);
                }
            }
        }
        i += 1;
    }
}

/// The groups of `trees` whose opening parenthesis is one the transcriber wrote around a
/// forwarded expression (`synth`: its position): delimited `from`, they become `to`.
fn regroup(trees: &mut [TokenTree], synth: &crate::fxhash::HashSet<u32>, from: Delimiter, to: Delimiter) {
    for t in trees {
        if let TokenTree::Group(g) = t {
            if g.delim == from && synth.contains(&g.span.lo) {
                g.delim = to;
            }
            regroup(&mut g.stream.trees, synth, from, to);
        }
    }
}

fn env_value(ctx: Option<&FileCtx>, name: &str, flags: u8) -> Option<String> {
    let v = env_value_inner(ctx, name);
    // a macro input outside the source: part of the crate's cache validity (stable.rs ledger)
    crate::crates::note_late_input_in(ctx.and_then(FileCtx::crate_env), ctx.map_or("", |c| c.krate.as_str()), crate::sip::LATE_ENV | flags, name, v.as_deref().map(|x| x.as_bytes()));
    v
}

fn env_value_inner(ctx: Option<&FileCtx>, name: &str) -> Option<String> {
    // a graph node's environment answers alone (its own variables and cargo's `[env]`, then the
    // process environment): no table by crate name
    if let Some(c) = ctx.filter(|c| c.env.is_some()) {
        return crate::crates::crate_env_in(c.crate_env(), &c.krate, name);
    }
    // cargo's per-crate environment as `makepad run` registered it (unitgraph.rs), then what Relax
    // knows from the crate's Cargo.toml, then cargo's `[env]` configuration, then the process
    // environment
    if let Some(c) = ctx {
        if let Some(v) = crate::crates::crate_env_registered(&c.krate, name) {
            return Some(v);
        }
        match name {
            "CARGO_MANIFEST_DIR" => return Some(c.manifest_dir.clone()),
            "CARGO_PKG_NAME" => return Some(c.pkg_name.clone()),
            "CARGO_PKG_VERSION" => return Some(c.pkg_version.clone()),
            "CARGO_CRATE_NAME" => return Some(crate::crates::base_crate_name(&c.krate).to_string()),
            _ => {}
        }
    }
    crate::crates::config_env_value(name).or_else(|| std::env::var(name).ok())
}

/// The value of tokens [a, z) when they are a literal or a literal-producing built-in call
/// (concat!, stringify!, env!, include_str!, ..); second: whether it is a string.
pub fn eval_lit_range(p: &crate::parser::Parser, a: usize, z: usize) -> Result<(String, bool), String> {
    eval_lit(p, a, z)
}

/// String-literal arguments (`"a", "b"`), nested built-ins expanded.
fn lit_args(p: &crate::parser::Parser, lo: usize, hi: usize) -> Result<Vec<String>, String> {
    let mut v = Vec::new();
    for (a, z) in split_commas(&p.toks, lo, hi) {
        v.push(eval_lit(p, a, z)?.0);
    }
    Ok(v)
}

/// concat!'s pieces: literals as rustc prints them in concat! (strings unquoted, numbers,
/// bools, chars), nested built-ins expanded.
fn concat_args(p: &crate::parser::Parser, lo: usize, hi: usize) -> Result<Vec<String>, String> {
    let mut v = Vec::new();
    for (a, z) in split_commas(&p.toks, lo, hi) {
        v.push(eval_lit(p, a, z)?.0);
    }
    Ok(v)
}

fn split_commas(toks: &(impl TokSeq + ?Sized), lo: usize, hi: usize) -> Vec<(usize, usize)> {
    let mut v = Vec::new();
    let mut depth = 0i32;
    let mut s = lo;
    for i in lo..hi {
        match toks.at(i).kind {
            T::OpenParen | T::OpenBracket | T::OpenBrace => depth += 1,
            T::CloseParen | T::CloseBracket | T::CloseBrace => depth -= 1,
            T::Comma if depth == 0 => {
                if i > s {
                    v.push((s, i));
                }
                s = i + 1;
            }
            _ => {}
        }
    }
    if hi > s {
        v.push((s, hi));
    }
    v
}

/// The value of a literal-producing argument: a literal, `-`literal, `true`/`false`, or a
/// nested built-in call (`env!(..)`, `stringify!(..)`, ...). Second: was it a string.
fn eval_lit(p: &crate::parser::Parser, a: usize, z: usize) -> Result<(String, bool), String> {
    let buf = Buf { src: p.src, ext: p.ext.view() };
    let toks = &p.toks;
    let text = |i: usize| String::from_utf8_lossy(buf.get(toks.at(i).lo, toks.at(i).hi)).into_owned();
    if z == a + 1 {
        let t = toks.at(a);
        let s = text(a);
        return match t.kind {
            T::Str | T::RawStr => Ok((lit_str_value(&s).unwrap_or_default(), true)),
            T::Char => Ok((crate::lit::unescape_str(&format!("\"{}\"", &s[1..s.len() - 1])), false)),
            T::Int | T::Float => Ok((num_lit_value(&s, t.kind == T::Int), false)),
            T::KwTrue | T::KwFalse => Ok((s, false)),
            _ => Err(format!("expected a literal, found `{}`", s)),
        };
    }
    if z == a + 2 && toks.at(a).kind == T::Minus && matches!(toks.at(a + 1).kind, T::Int | T::Float) {
        return Ok((format!("-{}", num_lit_value(&text(a + 1), toks.at(a + 1).kind == T::Int)), false));
    }
    // nested macro call: path ! ( .. )
    let mut i = a;
    while i < z && matches!(toks.at(i).kind, T::Ident | T::PathSep | T::KwCrate | T::Dollar) {
        i += 1;
    }
    if i > a && i + 2 < z + 1 && toks.at(i).kind == T::Not && matches!(toks.at(i + 1).kind, T::OpenParen | T::OpenBracket | T::OpenBrace) {
        let name = text(i - 1);
        let b = lookup(&name);
        if b != Builtin::None && z >= i + 3 {
            let out = expand_buf(p, b as u16, i + 2, z - 1, toks.at(a).lo, toks.at(z - 1).hi)?;
            if let Some(t0) = out.toks.first() {
                let s = &out.s[t0.lo as usize..t0.hi as usize];
                return match t0.kind {
                    T::Str | T::RawStr => Ok((lit_str_value(s).unwrap_or_default(), true)),
                    T::Int | T::Float => Ok((num_lit_value(s, t0.kind == T::Int), false)),
                    _ => Ok((s.to_string(), false)),
                };
            }
        }
    }
    Err(format!("expected a literal, found `{}`", stringify(buf, toks, a, z)))
}

/// A number literal as concat! writes it (rustc concat.rs over LitKind): an integer by its value
/// in decimal (`0x1b` -> "27", `1_000u32` -> "1000"), a float as written without its suffix and
/// underscores (`1_0.5e3f64` -> "10.5e3").
fn num_lit_value(s: &str, int: bool) -> String {
    let t = strip_num_suffix(s).replace('_', "");
    if !int {
        return t;
    }
    let (radix, digits) = match t.get(..2) {
        Some("0x") => (16, &t[2..]),
        Some("0o") => (8, &t[2..]),
        Some("0b") => (2, &t[2..]),
        _ => (10, &t[..]),
    };
    match u128::from_str_radix(digits, radix) {
        Ok(v) => v.to_string(),
        Err(_) => t,
    }
}

fn strip_num_suffix(s: &str) -> String {
    for suf in ["u8", "u16", "u32", "u64", "u128", "usize", "i8", "i16", "i32", "i64", "i128", "isize", "f32", "f64"] {
        if let Some(x) = s.strip_suffix(suf) {
            if !s.starts_with("0x") || suf.starts_with('u') || suf.starts_with('i') {
                return x.to_string();
            }
        }
    }
    s.to_string()
}

// ---------------------------------------------------------------- derives

/// A derive expansion as tokens over its own text (positions relative to the text, no Eof).
#[derive(Clone)]
pub struct Expansion {
    pub text: String,
    pub toks: Vec<Tok>,
    /// Every output token's source span, sorted by its spelling-buffer offset.
    pub origins: Vec<TokenOrigin>,
    /// Text ranges of tokens a proc macro made, with its crate's edition (`mark_made`).
    pub editions: Vec<(u32, u32, u16)>,
}

enum ItemOut {
    /// no derive to run (none named, or the item is cfg-disabled)
    Nothing,
    /// Resolution depends on the parser's lexical scope, unavailable to prescan.
    Deferred,
    Done(Expansion),
}

fn trace_on(what: &str) -> bool {
    crate::preload::relax_trace().map_or(false, |t| t.split(',').any(|x| x == what))
}

fn item_location(p: &crate::parser::Parser, mut origin: u32) -> (usize,usize) {
    for _ in 0..4096 {
        if origin < p.src.len() as u32 { break; }
        match p.exp_map.iter_rev().find(|(lo,hi,_)| *lo <= origin && origin <= *hi) {
            Some((_,_,at)) if at != origin => origin = at,
            _ => break,
        }
    }
    if origin >= p.src.len() as u32 {
        if let Some(span) = p.input_span(origin, origin + 1) { return (span.start.line as usize, span.start.column as usize); }
    }
    // the file's line starts are worked out once (FileCtx), not by counting from byte 0 per item
    match &p.bctx {
        Some(c) => c.byte_line_col(p.src, origin),
        None => crate::lexer::line_col(p.src, origin),
    }
}

fn same_tokens(a: &[Tok], b: &[Tok]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.kind == y.kind && x.lo == y.lo && x.hi == y.hi)
}

/// What a token the parser split in place (`>>` -> `>`, `&&` -> `&`, ..) or unraw'd was in the source.
const SPLIT_FORMS: [(&[u8], T); 10] = [
    (b">>", T::Shr), (b">=", T::Ge), (b">>=", T::ShrEq), (b"<<", T::Shl), (b"<=", T::Le),
    (b"<<=", T::ShlEq), (b"<-", T::LArrow), (b"&&", T::AndAnd), (b"||", T::OrOr), (b"+=", T::PlusEq),
];

/// The token as the lexer made it: `t` follows a gap that starts at `prev_hi`.
fn unsplit(buf: &Buf, prev_hi: u32, t: Tok) -> Tok {
    match t.kind {
        T::Ident if t.lo >= prev_hi + 2 && buf.get(t.lo - 2, t.lo) == b"r#" => Tok { kind: T::RawIdent, lo: t.lo - 2, hi: t.hi },
        T::Gt | T::Eq | T::Ge | T::Lt | T::Le | T::Minus | T::And | T::Or => {
            for n in [2u32, 1] {
                if t.lo < prev_hi + n {
                    continue;
                }
                let text = buf.get(t.lo - n, t.hi);
                if let Some(&(_, kind)) = SPLIT_FORMS.iter().find(|(s, _)| *s == text) {
                    return Tok { kind, lo: t.lo - n, hi: t.hi };
                }
            }
            t
        }
        _ => t,
    }
}

/// The tokens `lo..hi` of the parser, as the source spelled them, with positions relative to
/// `item_lo` and a closing Eof (what lexing the item's text gives).
fn item_tokens(p: &crate::parser::Parser, buf: &Buf, lo: usize, hi: usize, item_lo: u32) -> Vec<Tok> {
    let mut v = Vec::with_capacity(hi - lo + 1);
    let mut prev_hi = item_lo;
    for i in lo..hi {
        let t = unsplit(buf, prev_hi, p.toks.at(i));
        prev_hi = t.hi;
        v.push(Tok { kind: t.kind, lo: t.lo - item_lo, hi: t.hi - item_lo });
    }
    let e = prev_hi - item_lo;
    v.push(Tok { kind: T::Eof, lo: e, hi: e });
    v
}

/// The outer doc comments of `gap`, the source between an item's previous token and its first
/// (at `gap_lo`), as `#[doc = ".."]` trees, and where the first begins (`gap_lo + gap.len()`
/// when none): rustc hands a derive the item with all its outer attributes, the doc comments
/// before its first `#[..]` included (relax #106). The lexer drops comments, and a token stream
/// reads docs only from the gaps between its own tokens.
fn leading_docs(gap: &[u8], gap_lo: u32, span_of: &dyn Fn(u32, u32) -> Span) -> (u32, Vec<TokenTree>) {
    let mut first = gap_lo + gap.len() as u32;
    let mut docs = Vec::new();
    if !gap.windows(2).any(|w| w == b"//" || w == b"/*") {
        return (first, docs);
    }
    crate::pm_tokens::for_each_gap_doc(gap, |d| {
        if d.inner {
            return;
        }
        first = first.min(gap_lo + d.lo as u32);
        let t = Tok { kind: T::DocComment, lo: d.lo as u32, hi: d.hi as u32 };
        if let Ok(ts) = crate::pm_tokens::from_toks(gap, &[t], &|a, z| span_of(gap_lo + a, gap_lo + z)) {
            docs.extend(ts.trees);
        }
    });
    (first, docs)
}

/// Where an item's outer doc comments begin: rustc hands an attribute macro each of them as a
/// `#[doc = ".."]` attribute (derives take them through `leading_docs`). The lexer keeps no
/// comments as tokens, and expand_attr_macro reads docs from its item's text, so those before its
/// first token (`///` lines above its first attribute) are taken in here: the first outer `///` /
/// `/** */` between the token before the item (`gap_lo`: its end) and the item (`item_lo`), else
/// `item_lo`.
fn outer_docs_lo(text: &[u8], gap_lo: u32, item_lo: u32) -> u32 {
    if gap_lo >= item_lo || item_lo as usize > text.len() {
        return item_lo;
    }
    let gap = &text[gap_lo as usize..item_lo as usize];
    if !gap.windows(2).any(|w| w == b"//" || w == b"/*") {
        return item_lo;
    }
    let mut first = None;
    crate::pm_tokens::for_each_gap_doc(gap, |d| {
        if !d.inner && first.is_none() {
            first = Some(gap_lo + d.lo as u32);
        }
    });
    first.unwrap_or(item_lo)
}

/// `outer_docs_lo` for the parser's item starting at its token `lo` (authored source only:
/// expansion text keeps its doc attributes as tokens).
fn item_lo_with_docs(p: &crate::parser::Parser, lo: usize) -> u32 {
    let item_lo = p.toks.at(lo).lo;
    if item_lo as usize >= p.src.len() {
        return item_lo;
    }
    let gap_lo = if lo > 0 { p.toks.at(lo - 1).hi } else { 0 };
    outer_docs_lo(p.src, gap_lo, item_lo)
}

/// Registry operations used by the derive prescan and expansion.
trait DeriveHost: Sync {
    fn is_derive(&self, name: &str) -> bool;
    fn has_attr(&self, name: &str) -> bool;
    fn is_derive_helper(&self, name: &str, derives: &[String]) -> bool;
    fn scoped_derive(&self, name: &str) -> bool;
    fn derive_entry(&self, krate: &str, name: &str) -> Option<crate::macro_reg::Entry>;
    fn run_derive_entry(&self, sess: &std::sync::Arc<crate::Session>, krate: &str, env: Option<&std::sync::Arc<crate::crates::CrateEnv>>, name: &str,
        entry: &crate::macro_reg::Entry, item: &TokenStream, call: Span) -> Result<TokenStream, String>;
    fn entry_edition(&self, entry: &crate::macro_reg::Entry) -> u16;
}

struct RegHost;

impl DeriveHost for RegHost {
    fn is_derive(&self, name: &str) -> bool { is_derive(name) }
    fn has_attr(&self, name: &str) -> bool { crate::macro_reg::has_attr(name) }
    fn is_derive_helper(&self, name: &str, derives: &[String]) -> bool { crate::macro_reg::is_derive_helper(name, derives) }
    fn scoped_derive(&self, name: &str) -> bool { scoped_derive(name) }
    fn derive_entry(&self, krate: &str, name: &str) -> Option<crate::macro_reg::Entry> {
        crate::macro_reg::derive_entry(krate, name)
    }
    fn run_derive_entry(&self, sess: &std::sync::Arc<crate::Session>, krate: &str, env: Option<&std::sync::Arc<crate::crates::CrateEnv>>, name: &str,
        entry: &crate::macro_reg::Entry, item: &TokenStream, call: Span) -> Result<TokenStream, String> {
        crate::macro_reg::run_derive_entry(sess, krate, env, name, entry, item, call)
    }
    fn entry_edition(&self, entry: &crate::macro_reg::Entry) -> u16 { crate::macro_reg::entry_edition(entry) }
}

/// Derives of one item, from its source bytes (`item_lo`: its position, for diagnostics).
/// Linked derives run natively, the rest through the JIT host (pmhost.rs; any thread).
/// `docs`: the item's doc comments before its first token (leading_docs), as `#[doc]` trees.
fn expand_item_with(
    sess: &std::sync::Arc<crate::Session>, krate: &str, env: Option<&std::sync::Arc<crate::crates::CrateEnv>>, path: &str, item: &[u8], fresh: Vec<Tok>,
    docs: Vec<TokenTree>, item_lo: u32, location: (usize, usize), cfg: Option<&CfgSet>, edition: u16,
    authored: Option<&dyn Fn(u32, u32) -> Option<Span>>,
    resolve: Option<&dyn Fn(&str) -> Option<crate::macro_reg::Entry>>,
    host: &impl DeriveHost, failures: &mut Vec<PreFailure>,
) -> Result<ItemOut, (u32, String)> {
    let span_of = |a: u32, z: u32| authored.and_then(|f| f(item_lo + a, item_lo + z)).unwrap_or(Span { file: 0, lo: item_lo + a, hi: item_lo + z, start: LineColumn { line: 1, column: 1 }, end: LineColumn { line: 1, column: 1 } });
    // the item's own tokens (parsing rewrites tokens in place, `>>` closing two generic lists
    // becomes `>`: callers hand over the tokens as the source spelled them)
    if crate::parser::verify_tokens() {
        let mut lexed = Vec::new();
        if crate::lexer::lex(item, 2021, &mut lexed).is_err() || !same_tokens(&lexed, &fresh) {
            crate::tokbuf::verify_fail(&format!("derive input tokens differ from the lexed item text at {item_lo}: lexed {:?} given {:?} in `{}`", lexed.iter().map(|t| (t.kind, t.lo, t.hi)).collect::<Vec<_>>(), fresh.iter().map(|t| (t.kind, t.lo, t.hi)).collect::<Vec<_>>(), String::from_utf8_lossy(item)));
        }
    }
    let mut input = match to_stream_buf(Buf::plain(item), &fresh, 0, fresh.len(), &span_of) {
        Some(s) => s,
        None => return Err((item_lo, "unbalanced delimiters in derive input".to_string())),
    };
    input.trees.splice(0..0, docs);
    let (mut names, item_ts) = prepare_derive_input(input, cfg);
    // A spelling absent from the registry may be an imported alias. The
    // parallel prescan has no lexical scope, so leave that item to the parser.
    if resolve.is_none() && names.iter().any(|name| !host.is_derive(name)
        && crate::parser::derive::trait_path(name.rsplit("::").next().unwrap_or(name)).is_none()) {
        return Ok(ItemOut::Deferred);
    }
    names.retain(|name| host.is_derive(name) || resolve.is_some_and(|resolve| resolve(name).is_some()));
    // a `#[cfg]`-disabled item is gone before derives run (rustc strips it first)
    if names.is_empty() || !item_cfg_on(&item_ts.trees, cfg) {
        return Ok(ItemOut::Nothing);
    }
    if resolve.is_none() && names.iter().any(|name| host.scoped_derive(name)) { return Ok(ItemOut::Deferred); }
    if trace_on("pmhost") {
        eprintln!("pmhost: derive({}) on `{}`", names.join(", "), item_ts);
    }
    let call = span_of(0, item.len() as u32);
    // leading space: expansion ranges map to call sites by an inclusive range check, so two
    // expansions must not share an endpoint
    let mut out = Expansion { text: String::from(" "), toks: Vec::new(), origins: Vec::new(), editions: Vec::new() };
    let mut scratch = Vec::new();
    let mut expanded = false;
    for name in names {
        // The host selects a source-matched linked library or the sandboxed JIT.
        let entry = if host.scoped_derive(&name) { resolve.and_then(|resolve| resolve(&name)) } else { host.derive_entry(krate, &name) };
        let result = entry.as_ref().map(|entry| host.run_derive_entry(sess, krate, env, &name, entry, &item_ts, call));
        let r = match result {
            Some(r) => r,
            // A builtin or an unrelated crate's same-named derive has no host
            // here. It must not prevent later derives of this item from running.
            None => continue,
        };
        expanded = true;
        let ts = match r {
            Ok(ts) => ts,
            // the error stays at the item (`compile_error!` item); the file still loads
            Err(m) => {
                if trace_on("pmhost") {
                    eprintln!("pmhost: derive({}) failed: {}", name, m);
                }
                let e = TokBuf::compile_error(edition, &format!("derive({}): {}", name, m), true);
                emit_lexed(&e.s, &e.toks, call.into(), &mut out);
                let (line, col) = location;
                failures.push(PreFailure { line: line as u32, col: col as u32, name, msg: m });
                continue;
            }
        };
        let t0 = out.text.len();
        let o0 = out.origins.len();
        emit_tokens(&ts.trees, edition, &mut out, &mut scratch).map_err(|m| (item_lo, m))?;
        if let Some(entry) = &entry { mark_made(&mut out, o0, call, host.entry_edition(entry)); }
        if trace_on("expand:derive") {
            eprintln!("expand derive({}) @{} => {}", name, path, &out.text[t0..]);
        }
        out.text.push('\n');
    }
    Ok(if expanded { ItemOut::Done(out) } else { ItemOut::Nothing })
}

/// Appends lexed `text` (its tokens `toks`, Eof dropped) to an expansion.
fn emit_lexed(text: &str, toks: &[Tok], source: SourceSpan, out: &mut Expansion) {
    let base = out.text.len() as u32;
    out.text.push_str(text);
    for t in toks {
        if t.kind != T::Eof {
            out.toks.push(Tok { kind: t.kind, lo: t.lo + base, hi: t.hi + base });
            out.origins.push(TokenOrigin { lo: t.lo + base, hi: t.hi + base, source });
        }
    }
    out.text.push(' ');
}

/// Records which output tokens of `out` from `origins[from..]` on the proc macro made itself: the
/// ones spanned at its call site (`Span::call_site()`, `def_site()` and `mixed_site()` are that
/// span here, as are a parsed string's tokens and a new group's delimiters). rustc gives them
/// the expansion's edition, the macro crate's (rustc_expand proc_macro_server.rs: the call-site
/// context's outer expansion; ExpnData::edition), while a token taken from the input keeps its
/// own. Consecutive made tokens share one range.
fn mark_made(out: &mut Expansion, from: usize, call: Span, edition: u16) {
    if edition == 0 { return; }
    let call = SourceSpan::from(call);
    let mut open = false;
    for o in &out.origins[from..] {
        if o.source != call {
            open = false;
            continue;
        }
        match out.editions.last_mut() {
            Some(r) if open => r.1 = o.hi,
            _ => out.editions.push((o.lo, o.hi, edition)),
        }
        open = true;
    }
}

/// Proc-macro output trees straight to Relax tokens (and the text they point into): idents,
/// groups and single punctuation are classified directly; literals and multi-char
/// punctuation runs (Joint spacing, e.g. `::`, `->`, `..=`) by the lexer's own rules.
fn emit_tokens(trees: &[TokenTree], edition: u16, out: &mut Expansion, scratch: &mut Vec<Tok>) -> Result<(), String> {
    let mut i = 0;
    while i < trees.len() {
        match &trees[i] {
            TokenTree::Group(g) => {
                let (o, c, ko, kc) = match g.delimiter() {
                    Delimiter::Parenthesis => ("(", ")", T::OpenParen, T::CloseParen),
                    Delimiter::Brace => ("{", "}", T::OpenBrace, T::CloseBrace),
                    Delimiter::Bracket => ("[", "]", T::OpenBracket, T::CloseBracket),
                    Delimiter::None => ("", "", T::Eof, T::Eof),
                };
                if ko != T::Eof {
                    push_tok(out, o, ko, g.span.into());
                }
                emit_tokens(&g.stream.trees, edition, out, scratch)?;
                if kc != T::Eof {
                    push_tok(out, c, kc, g.span.into());
                }
            }
            TokenTree::Ident(id) => {
                let lo = out.text.len() as u32;
                let kind = if id.raw {
                    out.text.push_str("r#");
                    T::RawIdent
                } else {
                    crate::lexer::keyword(id.name.as_bytes(), edition).unwrap_or(T::Ident)
                };
                out.text.push_str(&id.name);
                out.toks.push(Tok { kind, lo, hi: out.text.len() as u32 });
                out.origins.push(TokenOrigin { lo, hi: out.text.len() as u32, source: id.span.into() });
                out.text.push(' ');
            }
            TokenTree::Literal(l) => {
                scratch.clear();
                crate::lexer::lex(l.text.as_bytes(), edition, scratch).map_err(|e| format!("invalid token literal: {}", e.msg))?;
                emit_lexed(&l.text, scratch, l.span.into(), out);
            }
            TokenTree::Punct(p) => {
                // lifetime: `'` (Joint) + ident
                if p.ch == '\'' {
                    if let Some(TokenTree::Ident(id)) = trees.get(i + 1) {
                        let lo = out.text.len() as u32;
                        out.text.push('\'');
                        out.text.push_str(&id.name);
                        out.toks.push(Tok { kind: T::Lifetime, lo, hi: out.text.len() as u32 });
                        let first = SourceSpan::from(p.span);
                        let last = SourceSpan::from(id.span);
                        if first.file == last.file {
                            out.origins.push(TokenOrigin { lo, hi: out.text.len() as u32, source: first.join(last) });
                        } else {
                            out.origins.push(TokenOrigin { lo, hi: lo + 1, source: first });
                            out.origins.push(TokenOrigin { lo: lo + 1, hi: out.text.len() as u32, source: last });
                        }
                        out.text.push(' ');
                        i += 2;
                        continue;
                    }
                }
                // a run of Joint puncts ending in the next one
                let mut j = i;
                while j + 1 < trees.len() {
                    match (&trees[j], &trees[j + 1]) {
                        (TokenTree::Punct(a), TokenTree::Punct(b)) if a.spacing == Spacing::Joint && b.ch != '\'' => j += 1,
                        _ => break,
                    }
                }
                // `#` never forms a compound Rust token. Lexing a Joint `#!`
                // fragment alone would mistake an inner attribute for a shebang.
                if j == i || p.ch == '#' {
                    if let Some(k) = single_punct(p.ch) {
                        let mut b = [0u8; 4];
                        push_tok(out, p.ch.encode_utf8(&mut b), k, p.span.into());
                        i += 1;
                        continue;
                    }
                }
                let mut run = String::new();
                let mut spans = Vec::new();
                for t in &trees[i..=j] {
                    if let TokenTree::Punct(q) = t {
                        let lo = run.len() as u32;
                        run.push(q.ch);
                        spans.push(TokenOrigin { lo, hi: run.len() as u32, source: q.span.into() });
                    }
                }
                scratch.clear();
                crate::lexer::lex(run.as_bytes(), edition, scratch).map_err(|e| format!("invalid punctuation: {}", e.msg))?;
                let base = out.text.len() as u32;
                out.text.push_str(&run);
                for t in scratch.iter().filter(|t| t.kind != T::Eof) {
                    out.toks.push(Tok { kind: t.kind, lo: base + t.lo, hi: base + t.hi });
                    let mut parts = spans.iter().filter(|s| s.lo < t.hi && t.lo < s.hi);
                    let first = *parts.next().expect("punctuation has an input span");
                    let mut origin = TokenOrigin { lo: base + t.lo, hi: base + first.hi.min(t.hi), source: first.source };
                    for part in parts {
                        if part.source.file == origin.source.file {
                            origin.hi = base + part.hi.min(t.hi);
                            origin.source = origin.source.join(part.source);
                        } else {
                            out.origins.push(origin);
                            origin = part.shifted(base);
                        }
                    }
                    out.origins.push(origin);
                }
                out.text.push(' ');
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    Ok(())
}

/// Proc-macro style trees as tokens over their own text (no origins).
pub fn trees_to_buf(trees: &[TokenTree], edition: u16) -> Result<TokBuf, String> {
    let mut out = Expansion { text: String::new(), toks: Vec::new(), origins: Vec::new(), editions: Vec::new() };
    emit_tokens(trees, edition, &mut out, &mut Vec::new())?;
    Ok(TokBuf::from_parts(edition, out.text, out.toks))
}

fn push_tok(out: &mut Expansion, s: &str, kind: T, source: SourceSpan) {
    let lo = out.text.len() as u32;
    out.text.push_str(s);
    out.toks.push(Tok { kind, lo, hi: out.text.len() as u32 });
    out.origins.push(TokenOrigin { lo, hi: out.text.len() as u32, source });
    out.text.push(' ');
}

fn single_punct(c: char) -> Option<T> {
    Some(match c {
        ',' => T::Comma,
        ';' => T::Semi,
        ':' => T::Colon,
        '.' => T::Dot,
        '#' => T::Pound,
        '$' => T::Dollar,
        '?' => T::Question,
        '@' => T::At,
        '~' => T::Tilde,
        '=' => T::Eq,
        '<' => T::Lt,
        '>' => T::Gt,
        '+' => T::Plus,
        '-' => T::Minus,
        '*' => T::Star,
        '/' => T::Slash,
        '%' => T::Percent,
        '^' => T::Caret,
        '!' => T::Not,
        '&' => T::And,
        '|' => T::Or,
        _ => return None,
    })
}

/// A host failure follows its expansion until the parser takes the item.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PreFailure {
    line: u32,
    col: u32,
    name: String,
    msg: String,
}

fn record_derive_failures(path: &str, item_lo: u32, failures: Vec<PreFailure>) {
    for f in failures {
        crate::macro_reg::derive_failed(path, item_lo, f.line, f.col, &f.name, &f.msg);
    }
}

struct PreEntry {
    result: Result<Option<Expansion>, (u32, String)>,
    failures: Vec<PreFailure>,
}

crate::memo_local! {
    /// Derive expansions by file, test cfg and item byte range.
    static PRE: std::cell::RefCell<crate::fxhash::HashMap<(String, bool, u32, u32), PreEntry>>;
}

/// Discards unconsumed expansions when the loader finishes with this crate.
#[must_use]
pub struct PreDerivesGuard {
    paths: Vec<String>,
    test_cfg: bool,
}

impl Drop for PreDerivesGuard {
    fn drop(&mut self) {
        if self.paths.is_empty() { return; }
        PRE.with(|m| m.borrow_mut().retain(|(p, test, _, _), _| {
            *test != self.test_cfg || self.paths.binary_search(p).is_err()
        }));
    }
}

#[cfg(test)]
pub(crate) fn seed_pre_derive_failure(path: &str, test_cfg: bool, item_lo: u32, item_hi: u32, name: &str, msg: &str) -> PreDerivesGuard {
    let failure = PreFailure { line: 1, col: 1, name: name.into(), msg: msg.into() };
    PRE.with(|m| m.borrow_mut().insert((path.into(), test_cfg, item_lo, item_hi),
        PreEntry { result: Ok(None), failures: vec![failure] }));
    PreDerivesGuard { paths: vec![path.into()], test_cfg }
}

#[cfg(test)]
pub(crate) fn has_pre_derive_entries(path: &str) -> bool {
    PRE.with(|m| m.borrow().keys().any(|(p, _, _, _)| p == path))
}

/// For an item `toks[lo..hi]` (outer attributes included) whose attributes name a derive Relax
/// runs: the derives' expansion as tokens. `Ok(None)`: nothing to expand.
pub fn derive_items(p: &crate::parser::Parser, attrs: &[crate::ast::Attr], lo: usize, hi: usize) -> Result<Option<Expansion>, (u32, String)> {
    crate::preload::timed(1, || derive_items_inner(p, attrs, lo, hi))
}

fn derive_items_inner(p: &crate::parser::Parser, attrs: &[crate::ast::Attr], lo: usize, hi: usize) -> Result<Option<Expansion>, (u32, String)> {
    let sess = p.session;
    // RELAX_DERIVES=0: derives are not expanded at all (baseline for measurements only)
    if crate::preload::derives_off(&p.session.options) {
        return Ok(None);
    }
    let buf = Buf { src: p.src, ext: p.ext.view() };
    let toks = &p.toks;
    let item_lo = toks.at(lo).lo;
    let item_hi = toks.at(hi.saturating_sub(1)).hi;
    // computed ahead on the worker threads?
    if let Some(c) = p.bctx.as_ref().filter(|_| !crate::macro_reg::declaring()) {
        if let Some(entry) = PRE.with(|m| m.borrow_mut().remove(&(c.path.clone(), c.cfg.holds("test"), item_lo, item_hi))) {
            crate::macro_reg::add_pre(true);
            record_derive_failures(&c.path, item_lo, entry.failures);
            return entry.result;
        }
    }
    // quick check: any attribute containing one of our derive names
    let mut any = false;
    let mut reusable = true;
    for a in attrs {
        let (alo, ahi) = (a.toks.lo as usize, a.toks.hi as usize);
        if ahi <= alo {
            continue;
        }
        let first = buf.get(toks.at(alo).lo, toks.at(alo).hi);
        if first != b"derive" && first != b"cfg_attr" {
            continue;
        }
        for i in alo..ahi {
            if toks.at(i).kind == T::Ident {
                let w = buf.get(toks.at(i).lo, toks.at(i).hi);
                if std::str::from_utf8(w).is_ok_and(|name| is_derive(name) || derive_entry(p, lo, name).is_some()) {
                    any = true;
                    reusable &= crate::macro_reg::reusable_derive(std::str::from_utf8(w).unwrap());
                }
            }
        }
    }
    if !any {
        return Ok(None);
    }
    let _profile = crate::load_profile::span(p.session.runtime.profile, "derive", p.bctx.as_ref().map_or("", |c| c.path.as_str()));
    // the doc comments before the item's first token (an authored item's: expansion text has
    // its docs as `#[doc]` tokens), which the reuse key covers with the item
    let (docs_lo, docs) = if item_lo < p.src.len() as u32 {
        let gap_lo = if lo == 0 { 0 } else { toks.at(lo - 1).hi.min(item_lo) };
        let span_of = |a: u32, z: u32| p.input_span(a, z).unwrap_or(Span { file: 0, lo: a, hi: z, start: LineColumn { line: 1, column: 1 }, end: LineColumn { line: 1, column: 1 } });
        leading_docs(&p.src[gap_lo as usize..item_lo as usize], gap_lo, &span_of)
    } else {
        (item_lo, Vec::new())
    };
    let key = if reusable && !crate::macro_reg::declaring() { crate::parse_work::key_tokens(p, "hosted-derive", docs_lo, item_hi, lo..hi, item_location(p, item_lo)) } else { None };
    let reused = crate::parse_work::get(&key);
    // RELAX_REUSE_VERIFY=1: every reused derive expansion is recomputed and must be identical.
    if reused.is_some() && !reuse_verify() { return Ok(reused); }
    crate::macro_reg::add_pre(false);
    // an item of expansion text has its tokens (as the source spelled them); an authored item's
    // tokens are the source's own (the parser's are the configured view: `#[cfg_attr]` expanded,
    // disabled items gone, synthetic `#[`)
    let fresh = if item_lo >= p.src.len() as u32 {
        item_tokens(p, &buf, lo, hi, item_lo)
    } else {
        let mut v = Vec::new();
        if crate::lexer::lex(buf.get(item_lo, item_hi), 2021, &mut v).is_err() {
            return Err((item_lo, "derive input does not lex".to_string()));
        }
        v
    };
    let cfg = p.bctx.as_ref().map(|c| &c.cfg);
    let path = p.bctx.as_ref().map_or("", |c| c.path.as_str());
    let mut failures = Vec::new();
    let r = expand_item_with(sess, &p.krate, p.bctx.as_ref().and_then(|c| c.env.as_ref()), path, buf.get(item_lo, item_hi), fresh, docs, item_lo,
        item_location(p, item_lo), cfg, p.edition, Some(&|lo, hi| p.input_span(lo, hi)),
        Some(&|name| derive_entry(p, lo, name)), &RegHost, &mut failures);
    record_derive_failures(path, item_lo, failures);
    match r? {
        ItemOut::Done(x) => {
            if let Some(reused) = reused {
                assert!(reused.text == x.text && format!("{:?}{:?}", reused.toks, reused.origins) == format!("{:?}{:?}", x.toks, x.origins),
                    "RELAX_REUSE_VERIFY: reused derive expansion differs at {item_lo}");
                return Ok(Some(reused));
            }
            if !x.text.contains("compile_error") { crate::parse_work::put(key, &x); }
            Ok(Some(x))
        }
        _ => Ok(None),
    }
}

/// The attribute macro on an item (`attrs`, as parsed): the index of the first attribute naming
/// a registered `#[proc_macro_attribute]` and its entry, excluding a helper attribute of
/// one of the item's derives (rustc: an attribute in scope as both would be ambiguous; makepad's
/// derives own many plain names). cfg_attr output is already in attribute order.
///
/// A hint attribute of relax-api is no macro to run: Relax reads it itself. Each one met (with
/// arguments it takes; others run the macro, which reports them) is added to `hints` by its
/// index. The caller keeps them on the item (item_hints::mark) when no macro replaces it. So are
/// relax-attr's effect directives and value contracts.
pub fn attr_macro_at(p: &crate::parser::Parser, attrs: &[crate::ast::Attr], hints: &mut Vec<(usize, crate::hints::RelaxHints)>) -> Option<(usize, crate::macro_reg::Entry)> {
    let buf = Buf { src: p.src, ext: p.ext.view() };
    let toks = &p.toks;
    let text = |i: usize| std::str::from_utf8(buf.get(toks.at(i).lo, toks.at(i).hi)).unwrap_or("").trim_start_matches("r#").to_string();
    let mut derives: Vec<String> = Vec::new();
    let mut cand = None;
    for (k, a) in attrs.iter().enumerate() {
        let (lo, hi) = (a.toks.lo as usize, a.toks.hi as usize);
        if hi <= lo || hi > toks.len() {
            continue;
        }
        let first = text(lo);
        // `derive` resolves as any attribute does: an import may bind another macro to it. A parse
        // ahead of its dependencies notes the question (MacroUse::asks_hold).
        if first == "derive" && scoped_proc_macro_entry(p, lo, &first, crate::macro_reg::Kind::Attr).is_none() {
            for i in lo + 1..hi {
                if toks.at(i).kind == T::Ident {
                    derives.push(text(i));
                }
            }
            continue;
        }
        if cand.is_some() {
            continue;
        }
        // the path: idents joined by `::`
        let mut i = lo;
        let mut last = String::new();
        let mut path = Vec::new();
        while i < hi {
            match toks.at(i).kind {
                T::Ident | T::RawIdent | T::KwCrate | T::KwSelfValue | T::KwSuper => {
                    last = text(i);
                    path.push(last.clone());
                }
                T::PathSep => { if i == lo { path.push(String::new()); } }
                _ => break,
            }
            i += 1;
        }
        // `#[relax(hot)]` / `#[relax(O2)]` / `#[relax(O3)]` / `#[relax(O3, always)]` (relax-attr): read by Relax
        // itself from the item's attributes (relax_level), never expanded; other arguments run
        // the macro, whose compile_error! reports them
        if last == "relax" && (relax_level_toks(&text, toks, i, hi).is_some() || relax_keep_toks(&text, toks, i, hi)) {
            continue;
        }
        let entry = if i != lo + 1 {
            // Qualified attributes resolve in their actual module. In particular, the
            // builtin emitted by a test proc macro must not call that macro again.
            p.macros.as_ref().and_then(|scope| scope.attr_path(&p.krate, &p.cur_module(), &path, &mut Default::default()))
        } else if crate::builtin_attrs::is_builtin_attr(&last) {
            // Builtin attributes are not imports from a dependency that happens to
            // export the same name (a crate's `path` attribute on a module). Only
            // lexical resolution may select a same-name proc macro here.
            scoped_proc_macro_entry(p, lo, &last, crate::macro_reg::Kind::Attr)
        } else {
            scoped_proc_macro_entry(p, lo, &last, crate::macro_reg::Kind::Attr)
                .or_else(|| crate::macro_reg::attr_entry_for(&p.krate, &last))
        };
        if let Some(entry) = entry {
            if crate::macro_reg::relax_api_entry(&entry) {
                if let Some(hint) = crate::item_hints::read_attr(&entry.fname, &text, toks, i, hi) {
                    hints.push((k, hint));
                    continue;
                }
            }
            // relax-attr's contracts: kept on the item for item_hints::mark, no macro run
            if crate::macro_reg::relax_attr_entry(&entry) && crate::item_hints::is_relax_contract(&entry.fname) {
                hints.push((k, crate::hints::RelaxHints::NONE));
                continue;
            }
            cand = Some((k, last, entry));
        }
    }
    let (k, name, entry) = cand?;
    if crate::macro_reg::is_derive_helper(&name, &derives) {
        return None;
    }
    Some((k, entry))
}

/// compiler/rustc_resolve/src/ident.rs `visit_scopes` / `hygienic_lexical_parent`:
/// module/block imports, then macro_use, then the std prelude. library/core/src/macros/mod.rs
/// defines test, bench and test_case as builtins; library/core/src/prelude/v1.rs exports them.
fn scoped_proc_macro_entry(p: &crate::parser::Parser, at: usize, name: &str, kind: crate::macro_reg::Kind) -> Option<crate::macro_reg::Entry> {
    if crate::macro_reg::in_world() { return None; }
    let scope = p.macros.as_ref()?;
    let module = p.cur_module();
    if p.may_import(name, &module, kind) {
        for uses in scoped_imports(p, at)? {
            if let Some(entry) = scope.proc_macro_import(&p.krate, &module, &uses, name, kind) { return entry; }
        }
    }
    scope.proc_macro_use(&p.krate, name, kind)
}

/// Imports visible at a token, ordered from the innermost item scope outward.
pub(crate) fn scoped_imports(p: &crate::parser::Parser, mut at: usize) -> Option<Vec<Vec<crate::macros::UseItem>>> {
    let module = p.cur_module();
    // The prescan's CrateMods flattens block imports into modules. Scan the enclosing
    // ranges instead, including later uses (Reference names/scopes.md: item scopes),
    // skipping sibling blocks/modules and stopping at the nearest module boundary.
    let mut ranges = Vec::new();
    loop {
        let start = (0..at).rev().find(|&i| p.toks.at(i).kind == T::Eof).map_or(0, |i| i + 1);
        let end = (at..p.toks.len()).find(|&i| p.toks.at(i).kind == T::Eof).unwrap_or(p.toks.len());
        let mut local = vec![(start, end)];
        let mut module_boundary = false;
        let mut i = start;
        while i < at {
            if matches!(p.toks.at(i).kind, T::OpenBrace | T::OpenParen | T::OpenBracket) {
                let close = p.tok_close_of(i, end)?;
                if close >= at && p.toks.at(i).kind == T::OpenBrace {
                    if i >= 2 && p.toks.at(i - 2).kind == T::KwMod {
                        local.clear();
                        module_boundary = true;
                    }
                    local.push((i + 1, close));
                    i += 1;
                } else {
                    i = close + 1;
                }
            } else { i += 1; }
        }
        ranges.extend(local.into_iter().rev());
        if module_boundary { break; }
        // Expansion tokens are appended after EOF; their outer scopes are at the call.
        let pos = p.toks.at(at).lo;
        let Some((_, (lo, hi, call))) = p.exp_map.floor(pos) else { break };
        if pos < lo || pos >= hi { break; }
        let Some(call_at) = (0..start).rev().find(|&i| p.toks.at(i).lo <= call && call < p.toks.at(i).hi) else { break };
        at = call_at;
    }
    let view = crate::parser::lazy_bodies::TokView::new(p.src, &p.toks, &p.ext);
    let mut imports = Vec::new();
    for (start, end) in ranges {
        let mut uses = Vec::new();
        let mut i = start;
        while i < end {
            match p.toks.at(i).kind {
                T::KwUse => {
                    let stop = (i + 1..end).find(|&j| p.toks.at(j).kind == T::Semi)?;
                    let active = p.bctx.as_ref().map_or(true, |ctx| {
                        let attrs = crate::cfg::attrs_before(view.src(), i, &ctx.cfg);
                        crate::cfg::active(view.src(), &attrs, &ctx.cfg)
                    });
                    if active {
                        let toks = p.toks.range(i + 1, stop);
                        let text = |k: usize| String::from_utf8_lossy(p.tok_text(toks[k])).trim_start_matches("r#").to_string();
                        crate::preload::use_tree(&text, &toks, 0, toks.len(), &[], &module, &crate::macros::UseVis::Private, &mut uses);
                    }
                    i = stop + 1;
                }
                T::OpenBrace | T::OpenParen | T::OpenBracket => i = p.tok_close_of(i, end)? + 1,
                _ => i += 1,
            }
        }
        imports.push(uses);
    }
    Some(imports)
}

/// Optimisation level of a `relax(..)` attribute's arguments at tokens [i, hi) (i at the `(`):
/// 2 = `(hot)` or `(O2)`, 3 = `(O3)`, 4 = `(O3, always)`; None for anything else.
pub fn relax_level_toks(text: &dyn Fn(usize) -> String, toks: &(impl TokSeq + ?Sized), i: usize, hi: usize) -> Option<u8> {
    if i >= hi || toks.at(i).kind != T::OpenParen {
        return None;
    }
    let args: Vec<String> = (i + 1..hi).map(|k| text(k)).collect();
    match args.iter().map(|a| a.as_str()).collect::<Vec<_>>().as_slice() {
        ["hot" | "O2", ")"] => Some(2),
        ["O3", ")"] => Some(3),
        ["O3", ",", "always", ")"] => Some(4),
        _ => None,
    }
}

/// Whether a `relax(..)` attribute's arguments at tokens [i, hi) are `(keep_reachable)`.
pub fn relax_keep_toks(text: &dyn Fn(usize) -> String, toks: &(impl TokSeq + ?Sized), i: usize, hi: usize) -> bool {
    i < hi && toks.at(i).kind == T::OpenParen && (i + 1..hi).map(|k| text(k)).collect::<Vec<_>>() == ["keep_reachable", ")"]
}

/// Runs attribute `attrs[k]` on tokens [lo, hi); `head` follows the outer attributes.
/// That attribute is removed and its output replaces the item. The arguments are the
/// tokens of the attribute's delimited group after the path (none for a bare `#[name]`). A
/// failed expansion leaves a `compile_error!` item and is a reported failure (derive_failed).
pub fn expand_attr_macro(p: &crate::parser::Parser, attrs: &[crate::ast::Attr], k: usize, entry: &crate::macro_reg::Entry, lo: usize, head: usize, hi: usize) -> Result<Expansion, (u32, String)> {
    let _timing = crate::parse_work::time(3);
    let buf = Buf { src: p.src, ext: p.ext.view() };
    let toks = &p.toks;
    let (alo, ahi) = (attrs[k].toks.lo as usize, attrs[k].toks.hi as usize);
    let item_lo = item_lo_with_docs(p, lo);
    let item_hi = toks.at(hi.saturating_sub(1)).hi;
    let path = p.bctx.as_ref().map_or("", |c| c.path.as_str());
    // the attribute's name and arguments
    let mut i = alo;
    let mut name = String::new();
    while i < ahi && matches!(toks.at(i).kind, T::Ident | T::RawIdent | T::KwCrate | T::KwSelfValue | T::KwSuper | T::PathSep) {
        if toks.at(i).kind != T::PathSep {
            name = String::from_utf8_lossy(buf.get(toks.at(i).lo, toks.at(i).hi)).trim_start_matches("r#").to_string();
        }
        i += 1;
    }
    let args: Vec<u8> = if i < ahi && matches!(toks.at(i).kind, T::OpenParen | T::OpenBracket | T::OpenBrace) && ahi >= i + 2 {
        buf.get(toks.at(i + 1).lo.min(toks.at(ahi - 1).lo), toks.at(ahi - 1).lo).to_vec()
    } else {
        Vec::new()
    };
    // a pure attribute macro's expansion is a function of the item's tokens and spans
    // (the derive reuse rule; the key covers the attribute, its arguments and the item)
    let key = if crate::macro_reg::reusable_attr(entry) {
        crate::parse_work::key_tokens(p, &format!("hosted-attr-{}-{}", entry.unit, entry.fname), item_lo, item_hi, lo..hi, item_location(p, item_lo))
    } else { None };
    let reused = crate::parse_work::get(&key);
    // RELAX_REUSE_VERIFY=1: every reused expansion is recomputed and must be identical.
    if reused.is_some() && !reuse_verify() { return Ok(reused.unwrap()); }
    let span_of = |a: u32, z: u32| p.input_span(a, z).unwrap_or(Span { file: 0, lo: a, hi: z, start: LineColumn { line: 1, column: 1 }, end: LineColumn { line: 1, column: 1 } });
    let stream = |text: &[u8], offset: u32| -> Result<TokenStream, (u32, String)> {
        let mut t = Vec::new();
        if crate::lexer::lex(text, 2021, &mut t).is_err() {
            return Err((item_lo, format!("#[{}] input does not lex", name)));
        }
        to_stream_buf(Buf::plain(text), &t, 0, t.len(), &|a, z| span_of(offset + a, offset + z)).ok_or_else(|| (item_lo, format!("unbalanced delimiters in #[{}] input", name)))
    };
    let args_lo = if i + 1 < ahi { toks.at(i + 1).lo.min(toks.at(ahi - 1).lo) } else { item_lo };
    let attr_ts = stream(&args, args_lo)?;
    // compiler/rustc_expand/src/config.rs: StripUnconfigured::process_cfg_attr/expand_cfg_attr;
    // expand.rs: InvocationCollector::take_first_attr. Configure before resolving, then remove
    // only the selected attribute. cfg_attr leaves sub-ranges, not literal `#[..]` wrappers.
    let body_lo = toks.at(head).lo;
    // Doc comments are attributes too, but are absent from the parser's Attr list.
    let prefix = buf.get(item_lo, body_lo);
    let mut leading = Vec::new();
    let opts = crate::lexer::LexOptions { edition: p.edition, trivia: true };
    crate::lexer::lex_with(prefix, &opts, &mut leading).map_err(|_| (item_lo, format!("#[{}] input does not lex", name)))?;
    let mut docs = Vec::new();
    let mut depth = 0;
    for t in leading {
        match t.kind {
            T::OpenParen | T::OpenBracket | T::OpenBrace => depth += 1,
            T::CloseParen | T::CloseBracket | T::CloseBrace => depth -= 1,
            T::DocComment if depth == 0 => {
                let doc = to_stream_buf(Buf::plain(prefix), &[t][..], 0, 1, &|a, z| span_of(item_lo + a, item_lo + z)).unwrap();
                docs.push((item_lo + t.lo, doc));
            }
            _ => {}
        }
    }
    let mut docs = docs.into_iter().peekable();
    let mut trees = Vec::new();
    for (j, a) in attrs.iter().enumerate() {
        if a.toks.lo == a.toks.hi { continue; }
        let start = toks.at(a.toks.lo as usize).lo;
        while docs.peek().is_some_and(|(lo, _)| *lo < start) {
            trees.extend(docs.next().unwrap().1.trees);
        }
        if j == k { continue; }
        // A `#[cfg]` of the item, before or after this attribute, held (the item is expanded) and
        // is gone from what the macro sees: rustc_expand expand.rs take_first_attr takes cfg
        // attributes before any macro attribute, and expand_cfg_true leaves a `cfg_trace` in its
        // place whose tokens are empty ("unobservable to token-based proc macros"). An item whose
        // tokens were configured first (demand.rs active_tokens) has no such attribute either.
        if toks.at(a.toks.lo as usize).kind == T::Ident && buf.get(start, toks.at(a.toks.lo as usize).hi) == b"cfg" { continue; }
        let end = toks.at(a.toks.hi as usize - 1).hi;
        let span = span_of(start, end);
        let mut hash = Punct::new('#', Spacing::Alone);
        hash.set_span(span);
        trees.push(TokenTree::Punct(hash));
        let mut group = Group::new(Delimiter::Bracket, stream(buf.get(start, end), start)?);
        group.set_span(span);
        trees.push(TokenTree::Group(group));
    }
    for (_, doc) in docs { trees.extend(doc.trees); }
    trees.extend(stream(buf.get(body_lo, item_hi), body_lo)?.trees);
    let item_ts = TokenStream { trees };
    let call = span_of(item_lo, item_hi);
    let mut out = Expansion { text: String::from(" "), toks: Vec::new(), origins: Vec::new(), editions: Vec::new() };
    match crate::macro_reg::run_attr(p.session, &p.krate, p.bctx.as_ref().and_then(|c| c.env.as_ref()), entry, &attr_ts, &item_ts, call) {
        Ok(ts) => {
            emit_tokens(&ts.trees, p.edition, &mut out, &mut Vec::new()).map_err(|m| (item_lo, m))?;
            mark_made(&mut out, 0, call, crate::macro_reg::entry_edition(entry));
            if trace_on("expand:attr") {
                eprintln!("expand #[{}] @{} => {}", name, path, out.text);
            }
            out.text.push('\n');
            if let Some(reused) = reused {
                assert!(reused.text == out.text && format!("{:?}{:?}", reused.toks, reused.origins) == format!("{:?}{:?}", out.toks, out.origins),
                    "RELAX_REUSE_VERIFY: reused #[{}] expansion differs at {item_lo}", name);
            }
            crate::parse_work::put(key, &out);
            return Ok(out);
        }
        Err(m) => {
            let (line,col) = item_location(p,item_lo);
            crate::macro_reg::derive_failed(path, item_lo,line as u32,col as u32, &format!("#[{}]", name), &m);
            let e = TokBuf::compile_error(p.edition, &format!("#[{}]: {}", name, m), true);
            emit_lexed(&e.s, &e.toks, call.into(), &mut out);
        }
    }
    out.text.push('\n');
    Ok(out)
}

/// Expands the derives of a crate's files ahead of parsing, in parallel (the parser takes
/// the results by item position; anything missed is expanded when parsed). `files`: (path,
/// source, tokens) as the macro prescan lexed them; `env`: the crate's graph node (FileCtx::env).
pub fn pre_expand_derives(krate: &str, env: Option<&std::sync::Arc<crate::crates::CrateEnv>>, files: &[(&str, &[u8], &[Tok])], cfg: &CfgSet, edition: u16) -> PreDerivesGuard {
    pre_expand_derives_with(krate, env, files, cfg, edition, &RegHost)
}

fn pre_expand_derives_with(krate: &str, env: Option<&std::sync::Arc<crate::crates::CrateEnv>>, files: &[(&str, &[u8], &[Tok])], cfg: &CfgSet, edition: u16, host: &impl DeriveHost) -> PreDerivesGuard {
    let sess = &cfg.session;
    let mut guard = PreDerivesGuard { paths: Vec::new(), test_cfg: cfg.holds("test") };
    if !cfg.session.options.derives || !cfg.session.options.pre_derives || crate::macro_reg::in_world() {
        return guard;
    }
    // sites: (file, item lo, item hi)
    let mut sites: Vec<(usize, u32, u32)> = Vec::new();
    for (fi, (_, src, toks)) in files.iter().enumerate() {
        derive_sites_with(src, toks, host, |lo, hi| sites.push((fi, lo, hi)));
    }
    if sites.is_empty() {
        return guard;
    }
    // line starts of the files with sites, once (each site's line/column)
    let mut lines: Vec<Vec<u32>> = vec![Vec::new(); files.len()];
    for &(fi, _, _) in &sites {
        if lines[fi].is_empty() {
            lines[fi] = crate::lexer::line_starts(files[fi].1);
        }
    }
    let t_wall = std::time::Instant::now();
    let jobs = crate::preload::jobs();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let expand_sites = || {
        let mut out = Vec::new();
        loop {
            let k = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if k >= sites.len() {
                break;
            }
            let (fi, lo, hi) = sites[k];
            let src = files[fi].1;
            let before = files[fi].2.partition_point(|t| t.lo < lo);
            let gap_lo = if before == 0 { 0 } else { files[fi].2[before - 1].hi.min(lo) };
            let span_of = |a: u32, z: u32| Span { file: 0, lo: a, hi: z, start: LineColumn { line: 1, column: 1 }, end: LineColumn { line: 1, column: 1 } };
            let (_, docs) = leading_docs(&src[gap_lo as usize..lo as usize], gap_lo, &span_of);
            let mut failures = Vec::new();
            let result = expand_item_with(sess, krate, env, files[fi].0, &src[lo as usize..hi as usize],
                site_tokens(files[fi].2, lo, hi), docs, lo, crate::lexer::line_col_at(&lines[fi], src.len(), lo),
                Some(cfg), edition, None, None, host, &mut failures);
            out.push((k, result, failures));
        }
        out
    };
    // One job runs on this thread: a single-thread load (`preload::SINGLE`) is the owner's while
    // the program runs, where an expansion's host request runs in place; on a pool thread that
    // request would wait for the owner, which waits here for that thread (a live edit's macro
    // world build hung in this join).
    let results = if jobs <= 1 {
        vec![expand_sites()]
    } else {
        crate::pool::scope(|sc| {
            let mut hs = Vec::new();
            for _ in 0..jobs.min(sites.len()) {
                hs.push(sc.spawn(&expand_sites));
            }
            let mut all = Vec::new();
            for h in hs {
                if let Ok(v) = h.join() {
                    all.push(v);
                }
            }
            all
        })
    };
    PRE.with(|m| {
        let mut m = m.borrow_mut();
        let mut inserted = vec![false; files.len()];
        for v in results {
            for (k, r, failures) in v {
                let (fi, lo, hi) = sites[k];
                let r = match r {
                    Ok(ItemOut::Done(x)) => Ok(Some(x)),
                    Ok(ItemOut::Nothing) => Ok(None),
                    Ok(ItemOut::Deferred) => continue,
                    Err(e) => Err(e),
                };
                let path = files[fi].0;
                m.insert((path.to_owned(), guard.test_cfg, lo, hi), PreEntry { result: r, failures });
                if !inserted[fi] {
                    inserted[fi] = true;
                    guard.paths.push(path.to_owned());
                }
            }
        }
    });
    guard.paths.sort_unstable();
    guard.paths.dedup();
    crate::macro_reg::add_pre_wall(t_wall.elapsed().as_nanos() as u64);
    guard
}

/// The prescan's tokens of the byte range `lo..hi`, relative to `lo`, with a closing Eof.
fn site_tokens(toks: &[Tok], lo: u32, hi: u32) -> Vec<Tok> {
    let a = toks.partition_point(|t| t.lo < lo);
    let b = toks.partition_point(|t| t.hi <= hi);
    let mut v: Vec<Tok> = toks[a..b.max(a)].iter().filter(|t| t.kind != T::Eof).map(|t| Tok { kind: t.kind, lo: t.lo - lo, hi: t.hi - lo }).collect();
    v.push(Tok { kind: T::Eof, lo: hi - lo, hi: hi - lo });
    v
}

fn is_open_delim(kind: T) -> bool {
    matches!(kind, T::OpenParen | T::OpenBracket | T::OpenBrace)
}

/// Collect derive names and possible attribute macros from one outer attribute.
fn prescan_derive_attr<'a>(
    src: &'a [u8], attr: &[Tok], host: &impl DeriveHost,
    derives: &mut Vec<String>, attr_macros: &mut Vec<&'a str>,
) -> bool {
    let word = |t: Tok| {
        std::str::from_utf8(&src[t.lo as usize..t.hi as usize]).unwrap_or("").trim_start_matches("r#")
    };
    let Some(first) = attr.first() else { return false };
    let name = word(*first);
    let derive = name == "derive" && attr.get(1).map_or(true, |t| t.kind == T::OpenParen);
    if derive || name == "cfg_attr" {
        let mut has = false;
        for (i, t) in attr.iter().enumerate().skip(1) {
            if !matches!(t.kind, T::Ident | T::RawIdent) { continue; }
            let w = word(*t);
            let registered = host.is_derive(w);
            has |= registered;
            if derive || registered { derives.push(w.to_owned()); }
            if !derive && !matches!(w, "derive" | "cfg" | "cfg_attr")
                && (attr[i - 1].kind == T::PathSep || !crate::builtin_attrs::is_builtin_attr(w))
                && host.has_attr(w) {
                attr_macros.push(w);
            }
        }
        return has;
    }
    let mut last = "";
    let mut qualified = false;
    for t in attr {
        match t.kind {
            T::PathSep => qualified = true,
            T::Ident | T::RawIdent | T::KwCrate | T::KwSelfValue | T::KwSuper => last = word(*t),
            _ => break,
        }
    }
    if !last.is_empty() && (qualified || !crate::builtin_attrs::is_builtin_attr(last)) && host.has_attr(last) {
        attr_macros.push(last);
    }
    false
}

/// Exclusive end of an item. Jump over nested delimiters so only header-level angles
/// count and a const argument's brace is never mistaken for the body.
fn prescan_item_end(toks: &[Tok], mut at: usize, attr_macro: bool) -> Option<usize> {
    let mut angles = 0usize;
    let mut in_where = false;
    while at < toks.len() {
        match toks[at].kind {
            T::OpenBrace if angles == 0 => return Some(match_close(toks, at)? + 1),
            T::OpenParen | T::OpenBracket | T::OpenBrace => at = match_close(toks, at)?,
            T::Lt => angles += 1,
            T::Shl => angles += 2,
            T::Gt => angles = angles.checked_sub(1)?,
            T::Shr => angles = angles.checked_sub(2)?,
            T::KwWhere if angles == 0 => in_where = true,
            T::Semi if angles == 0 => return Some(at + 1),
            T::Comma if attr_macro && angles == 0 && !in_where => return Some(at),
            T::CloseParen | T::CloseBracket | T::CloseBrace => return attr_macro.then_some(at),
            T::Eof => return None,
            _ => {}
        }
        at += 1;
    }
    None
}

/// Items carrying a hosted derive, from the first outer attribute through the last item
/// token. The parser expands any item the raw scan leaves out.
fn derive_sites_with(src: &[u8], toks: &[Tok], host: &impl DeriveHost, mut f: impl FnMut(u32, u32)) {
    let text = |i: usize| &src[toks[i].lo as usize..toks[i].hi as usize];
    let kind = |i: usize| toks.get(i).map_or(T::Eof, |t| t.kind);
    let mut i = 0;
    while i < toks.len() {
        // Macro inputs and definitions are opaque, including both groups of `macro m(..) {..}`.
        let macro_def = kind(i) == T::Ident && text(i) == b"macro" && matches!(kind(i + 1), T::Ident | T::RawIdent);
        let group = if kind(i) == T::Pound && kind(i + 1) == T::Not && kind(i + 2) == T::OpenBracket {
            Some(i + 2)
        } else if kind(i) == T::Ident && text(i) == b"macro_rules" && kind(i + 1) == T::Not
            && kind(i + 2).is_ident_like() && is_open_delim(kind(i + 3)) {
            Some(i + 3)
        } else if macro_def && matches!(kind(i + 2), T::OpenBrace | T::OpenParen) {
            Some(i + 2)
        } else if matches!(kind(i), T::Ident | T::RawIdent) && kind(i + 1) == T::Not && is_open_delim(kind(i + 2)) {
            Some(i + 2)
        } else { None };
        if let Some(open) = group {
            let Some(close) = match_close(toks, open) else { return };
            i = close + 1;
            if macro_def && kind(open) == T::OpenParen && kind(i) == T::OpenBrace {
                let Some(close) = match_close(toks, i) else { return };
                i = close + 1;
            }
            continue;
        }

        if kind(i) != T::Pound || kind(i + 1) != T::OpenBracket || (i > 0 && kind(i - 1) == T::Pound) {
            i += 1;
            continue;
        }
        let start = i;
        let mut has_derive = false;
        let mut derives = Vec::new();
        let mut attr_macros = Vec::new();
        while kind(i) == T::Pound && kind(i + 1) == T::OpenBracket {
            let Some(close) = match_close(toks, i + 1) else { return };
            has_derive |= prescan_derive_attr(src, &toks[i + 2..close], host, &mut derives, &mut attr_macros);
            i = close + 1;
        }
        let attr_macro = attr_macros.iter().any(|a| !host.is_derive_helper(a, &derives));
        if !has_derive && !attr_macro { continue; }

        let mut k = i;
        if kind(k) == T::KwPub {
            k += 1;
            if kind(k) == T::OpenParen {
                let Some(close) = match_close(toks, k) else { return };
                k = close + 1;
            }
        }
        if attr_macro {
            // A registered attribute can replace the entire item, including local items inside it.
            loop {
                match kind(k) {
                    T::KwAsync | T::KwConst | T::KwUnsafe => k += 1,
                    T::KwExtern => {
                        k += 1;
                        if matches!(kind(k), T::Str | T::RawStr) { k += 1; }
                    }
                    _ => break,
                }
            }
        }
        let adt = matches!(kind(k), T::KwStruct | T::KwEnum) || (kind(k) == T::Ident && text(k) == b"union");
        if attr_macro && (adt || matches!(kind(k), T::KwMod | T::KwFn | T::KwImpl | T::KwTrait)) {
            let Some(end) = prescan_item_end(toks, k + 1, true) else { return };
            i = end;
        } else if !attr_macro && adt && matches!(kind(k + 1), T::Ident | T::RawIdent) {
            let Some(end) = prescan_item_end(toks, k + 2, false) else { return };
            if !toks[start..end].iter().any(|t| matches!(t.kind, T::Dollar | T::RawBody | T::Interp)) {
                f(toks[start].lo, toks[end - 1].hi);
            }
            i = end;
        }
    }
}

fn match_close(toks: &[Tok], open: usize) -> Option<usize> {
    let mut d = 0i32;
    for k in open..toks.len() {
        match toks[k].kind {
            T::OpenParen | T::OpenBracket | T::OpenBrace => d += 1,
            T::CloseParen | T::CloseBracket | T::CloseBrace => {
                d -= 1;
                if d == 0 {
                    return Some(k);
                }
            }
            T::Eof => return None,
            _ => {}
        }
    }
    None
}

/// A derive Relax can run (through the JIT host).
fn is_derive(name: &str) -> bool {
    crate::macro_reg::has_derive(name.rsplit("::").next().unwrap_or(name))
}

fn scoped_derive(name: &str) -> bool {
    name.contains("::") || crate::parser::derive::EXPANDED.contains(&name) || crate::macro_reg::has_derive_collision(name) || !is_derive(name)
}

/// rustc_resolve resolves compiler and hosted derives in the same macro namespace.
/// A dependency exporting `Debug` does not put that macro in the caller's scope.
pub(crate) fn derive_entry(p: &crate::parser::Parser, at: usize, name: &str) -> Option<crate::macro_reg::Entry> {
    if crate::macro_reg::in_world() { return None; }
    let path: Vec<String> = name.split("::").map(str::to_owned).collect();
    if path.len() > 1 {
        p.macros.as_ref()?.proc_macro_path(&p.krate, &p.cur_module(), &path, crate::macro_reg::Kind::Derive, &mut Default::default())
    } else { scoped_proc_macro_entry(p, at, name, crate::macro_reg::Kind::Derive) }
}

/// Do the item's own leading `#[cfg(..)]` attributes hold?
fn item_cfg_on(trees: &[TokenTree], cfg: Option<&CfgSet>) -> bool {
    let mut i = 0;
    while i + 1 < trees.len() {
        match (&trees[i], &trees[i + 1]) {
            (TokenTree::Punct(p), TokenTree::Group(g)) if p.as_char() == '#' && g.delimiter() == Delimiter::Bracket => {
                let inner = g.stream().trees;
                if let (Some(TokenTree::Ident(id)), Some(TokenTree::Group(args))) = (inner.first(), inner.get(1)) {
                    if id.to_string() == "cfg" && !cfg_holds(&args.stream().trees, cfg) {
                        return false;
                    }
                }
                i += 2;
            }
            _ => break,
        }
    }
    true
}

/// rustc's derive input: `cfg_attr` expanded, `#[cfg]`-false generics/fields/variants removed (cfg_eval),
/// the `#[derive]` attributes taken off. Returns all derive paths in order and the item.
fn prepare_derive_input(input: TokenStream, cfg: Option<&CfgSet>) -> (Vec<String>, TokenStream) {
    let mut names = Vec::new();
    let trees = expand_cfg_attrs(input.trees, cfg);
    // take `#[derive(..)]` attributes off the item (leading attributes only)
    let mut out = Vec::new();
    let mut i = 0;
    while i < trees.len() {
        if let (TokenTree::Punct(p), Some(TokenTree::Group(g))) = (&trees[i], trees.get(i + 1)) {
            if p.as_char() == '#' && g.delimiter() == Delimiter::Bracket {
                let inner = &g.stream().trees;
                if let Some(TokenTree::Ident(id)) = inner.first() {
                    if id.to_string() == "derive" {
                        if let Some(TokenTree::Group(args)) = inner.get(1) {
                            // Keep qualification until macro-namespace resolution.
                            let mut path = String::new();
                            for t in &args.stream().trees {
                                match t {
                                    TokenTree::Ident(x) => path.push_str(&x.to_string()),
                                    TokenTree::Punct(p) if p.as_char() == ':' => path.push(':'),
                                    TokenTree::Punct(p) if p.as_char() == ',' => {
                                        if !path.is_empty() { names.push(std::mem::take(&mut path)); }
                                        path.clear();
                                    }
                                    _ => {}
                                }
                            }
                            if !path.is_empty() { names.push(path); }
                        }
                        i += 2;
                        continue;
                    }
                }
            }
        }
        out.push(trees[i].clone());
        i += 1;
    }
    // cfg-strip generic parameters, then fields / variants in the item's body groups
    let out = strip_body(strip_generics(out, cfg), cfg);
    (names, TokenStream { trees: out })
}

/// `#[cfg_attr(pred, a, b)]` -> `#[a] #[b]` when pred holds, nothing otherwise (outer
/// attributes at this level).
fn expand_cfg_attrs(trees: Vec<TokenTree>, cfg: Option<&CfgSet>) -> Vec<TokenTree> {
    let mut out = Vec::with_capacity(trees.len());
    let mut i = 0;
    while i < trees.len() {
        if let (TokenTree::Punct(p), Some(TokenTree::Group(g))) = (&trees[i], trees.get(i + 1)) {
            if p.as_char() == '#' && g.delimiter() == Delimiter::Bracket {
                let inner = g.stream().trees;
                if let (Some(TokenTree::Ident(id)), Some(TokenTree::Group(args))) = (inner.first(), inner.get(1)) {
                    if id.to_string() == "cfg_attr" {
                        let parts = split_trees(&args.stream().trees);
                        if let Some((pred, rest)) = parts.split_first() {
                            if cfg_holds(pred, cfg) {
                                for a in rest {
                                    if a.is_empty() {
                                        continue;
                                    }
                                    let mut hash = Punct::new('#', Spacing::Alone);
                                    hash.set_span(p.span());
                                    out.push(TokenTree::Punct(hash));
                                    let mut ng = Group::new(Delimiter::Bracket, TokenStream { trees: a.clone() });
                                    ng.set_span(g.span());
                                    // nested cfg_attr
                                    let exp = expand_cfg_attrs(vec![out.pop().unwrap(), TokenTree::Group(ng)], cfg);
                                    out.extend(exp);
                                }
                            }
                        }
                        i += 2;
                        continue;
                    }
                }
            }
        }
        out.push(trees[i].clone());
        i += 1;
    }
    out
}

fn split_trees(trees: &[TokenTree]) -> Vec<Vec<TokenTree>> {
    let mut v = vec![Vec::new()];
    for t in trees {
        if let TokenTree::Punct(p) = t {
            if p.as_char() == ',' {
                v.push(Vec::new());
                continue;
            }
        }
        v.last_mut().unwrap().push(t.clone());
    }
    if v.last().map_or(false, |x| x.is_empty()) {
        v.pop();
    }
    v
}

/// A cfg predicate over trees (`all(..)`, `any(..)`, `not(..)`, `name`, `name = "v"`).
pub fn cfg_holds(pred: &[TokenTree], cfg: Option<&CfgSet>) -> bool {
    let cfg = match cfg {
        Some(c) => c,
        None => return true,
    };
    match pred {
        [TokenTree::Ident(f), TokenTree::Group(g)] if g.delimiter() == Delimiter::Parenthesis => {
            let parts = split_trees(&g.stream().trees);
            match f.to_string().as_str() {
                "all" => parts.iter().all(|x| cfg_holds(x, Some(cfg))),
                "any" => parts.iter().any(|x| cfg_holds(x, Some(cfg))),
                "not" => parts.len() == 1 && !cfg_holds(&parts[0], Some(cfg)),
                _ => false,
            }
        }
        // `cfg(true)` / `cfg(false)` (boolean literals, stable since 1.88)
        [TokenTree::Ident(n)] if n.to_string() == "true" => true,
        [TokenTree::Ident(n)] if n.to_string() == "false" => false,
        [TokenTree::Ident(n)] => cfg.set.iter().any(|x| *x == n.to_string()),
        [TokenTree::Ident(n), TokenTree::Punct(e), TokenTree::Literal(v)] if e.as_char() == '=' => {
            let v = v.to_string();
            { let k = format!("{}={}", n, v.trim_matches('"')); cfg.set.iter().any(|x| *x == k) }
        }
        _ => false,
    }
}

/// Generic parameters use the same cfg filtering and comma splitting as fields.
fn strip_generics(mut trees: Vec<TokenTree>, cfg: Option<&CfgSet>) -> Vec<TokenTree> {
    let Some(kw) = trees.iter().position(|t| matches!(t, TokenTree::Ident(i) if matches!(i.to_string().as_str(), "struct" | "enum" | "union"))) else {
        return trees;
    };
    // The item name is followed immediately by its optional `<..>` list.
    let start = kw + 2;
    if !matches!(trees.get(start), Some(TokenTree::Punct(p)) if p.as_char() == '<') {
        return trees;
    }
    let mut angle = 1i32;
    for i in start + 1..trees.len() {
        if let TokenTree::Punct(p) = &trees[i] {
            match p.as_char() {
                '<' => angle += 1,
                '>' => {
                    // `->` in a bound or default type is not a closing angle.
                    let arrow = matches!(&trees[i - 1], TokenTree::Punct(q) if q.as_char() == '-' && q.spacing() == Spacing::Joint);
                    if !arrow { angle -= 1; }
                }
                _ => {}
            }
        }
        if angle == 0 {
            let params = strip_elems(trees[start + 1..i].to_vec(), cfg, false);
            trees.splice(start + 1..i, params);
            break;
        }
    }
    trees
}

/// Removes `#[cfg(false)]` elements from the item's body: struct fields, tuple fields, enum
/// variants and their fields; expands cfg_attr on them.
fn strip_body(trees: Vec<TokenTree>, cfg: Option<&CfgSet>) -> Vec<TokenTree> {
    let is_enum = trees.iter().any(|t| matches!(t, TokenTree::Ident(i) if i.to_string() == "enum"));
    let mut out = Vec::with_capacity(trees.len());
    let mut seen_kw = false;
    for t in trees {
        if let TokenTree::Ident(i) = &t {
            let s = i.to_string();
            if s == "struct" || s == "enum" || s == "union" {
                seen_kw = true;
            }
        }
        match t {
            TokenTree::Group(g) if seen_kw && matches!(g.delimiter(), Delimiter::Brace | Delimiter::Parenthesis) => {
                let elems = strip_elems(g.stream().trees, cfg, is_enum);
                let mut ng = Group::new(g.delimiter(), TokenStream { trees: elems });
                ng.set_span(g.span());
                out.push(TokenTree::Group(ng));
            }
            t => out.push(t),
        }
    }
    out
}

fn strip_elems(trees: Vec<TokenTree>, cfg: Option<&CfgSet>, variants: bool) -> Vec<TokenTree> {
    let trees = expand_cfg_attrs(trees, cfg);
    // split at top-level commas (generic args `<..,..>` in field types: track angle depth)
    let mut elems: Vec<Vec<TokenTree>> = vec![Vec::new()];
    let mut angle = 0i32;
    for t in trees {
        if let TokenTree::Punct(p) = &t {
            match p.as_char() {
                '<' => angle += 1,
                '>' => {
                    // `->` in fn pointer types is not a closing angle
                    let arrow = matches!(elems.last().and_then(|e| e.last()), Some(TokenTree::Punct(q)) if q.as_char() == '-' && q.spacing() == Spacing::Joint);
                    if !arrow {
                        angle -= 1;
                    }
                }
                ',' if angle <= 0 => {
                    elems.last_mut().unwrap().push(t);
                    elems.push(Vec::new());
                    continue;
                }
                _ => {}
            }
        }
        elems.last_mut().unwrap().push(t);
    }
    let mut out = Vec::new();
    for mut e in elems {
        // leading attributes: any `#[cfg(p)]` with p false drops the element
        let mut keep = true;
        let mut i = 0;
        while i + 1 < e.len() {
            match (&e[i], &e[i + 1]) {
                (TokenTree::Punct(p), TokenTree::Group(g)) if p.as_char() == '#' && g.delimiter() == Delimiter::Bracket => {
                    let inner = g.stream().trees;
                    if let (Some(TokenTree::Ident(id)), Some(TokenTree::Group(args))) = (inner.first(), inner.get(1)) {
                        if id.to_string() == "cfg" && !cfg_holds(&args.stream().trees, cfg) {
                            keep = false;
                        }
                    }
                    i += 2;
                }
                _ => break,
            }
        }
        if !keep {
            continue;
        }
        if variants {
            // a variant's own fields
            for t in e.iter_mut() {
                if let TokenTree::Group(g) = t {
                    if matches!(g.delimiter(), Delimiter::Brace | Delimiter::Parenthesis) {
                        let inner = strip_elems(g.stream().trees, cfg, false);
                        let mut ng = Group::new(g.delimiter(), TokenStream { trees: inner });
                        ng.set_span(g.span());
                        *t = TokenTree::Group(ng);
                    }
                }
            }
        }
        out.extend(e);
    }
    out
}

// ---------------------------------------------------------------- prescan

/// A function-like proc macro run by the JIT host (not built in): called at item
/// position, it may define `macro_rules!` (generic: nothing tells which ones do), so the crate's
/// macro prescan runs it and keeps what it defines -- as rustc, where a proc macro's output
/// macro_rules are visible to the items after it.
pub fn prescan_hosted(name: &str) -> bool {
    lookup(name) == Builtin::None && crate::macro_reg::bang_index(name).is_some()
}

/// Macro definitions a hosted item macro creates (makepad's `script_err_gen!(name)` defines
/// `macro_rules! name`): run at the crate's macro prescan so later files see them; `env`: the
/// crate's graph node (FileCtx::env).
pub fn prescan_defs(cfg: &CfgSet, name: &str, arg_src: &[u8], krate: &str, env: Option<&std::sync::Arc<crate::crates::CrateEnv>>) -> Vec<crate::macros::MacroDef> {
    let sess = &cfg.session;
    let v = Vec::new();
    if !prescan_hosted(name) {
        return v;
    }
    let mut toks = Vec::new();
    if crate::lexer::lex(arg_src, 2021, &mut toks).is_err() {
        return v;
    }
    let span_of = |a: u32, z: u32| Span { file: 0, lo: a, hi: z, start: LineColumn { line: 1, column: 1 }, end: LineColumn { line: 1, column: 1 } };
    let input = match to_stream(arg_src, &toks, 0, toks.len() - 1, &span_of) {
        Some(s) => s,
        None => return v,
    };
    let r = match crate::macro_reg::bang_index_for(krate, name).or_else(|| crate::macro_reg::bang_index(name)) {
        Some(i) => crate::macro_reg::run_bang_in(sess, krate, env, i, input, Span::DUMMY),
        None => return v,
    };
    let text = match r.map(|ts| render(&ts)) {
        Ok(t) => t,
        Err(_) => return v,
    };
    prescan_rules(text.as_bytes(), krate, cfg)
}

fn prescan_rules(tb: &[u8], krate: &str, cfg: &CfgSet) -> Vec<crate::macros::MacroDef> {
    let mut v = Vec::new();
    // `#[macro_export] macro_rules! name { .. }`
    let mut t2 = Vec::new();
    if crate::lexer::lex(tb, 2021, &mut t2).is_err() {
        return v;
    }
    let tx = |i: usize| &tb[t2[i].lo as usize..t2[i].hi as usize];
    let source = crate::cfg::Src { src: tb, plain: &t2, ext: &[], parts: None };
    let mut modules = vec![(0u32, crate::preload::file_cfg_active(tb, &t2, cfg))];
    let mut depth = 0u32;
    let mut i = 0;
    while i + 3 < t2.len() {
        match t2[i].kind {
            T::OpenBrace => depth += 1,
            T::CloseBrace => {
                if modules.len() > 1 && modules.last().unwrap().0 == depth { modules.pop(); }
                depth = depth.saturating_sub(1);
            }
            T::KwMod if t2[i + 2].kind == T::OpenBrace => {
                let attrs = crate::cfg::attrs_before(source, i, cfg);
                let active = modules.last().unwrap().1 && crate::cfg::active(source, &attrs, cfg)
                    && crate::preload::file_cfg_active(tb, &t2[i + 3..], cfg);
                modules.push((depth + 1, active));
            }
            _ => {}
        }
        if t2[i].kind == T::Ident && tx(i) == b"macro_rules" && t2[i + 1].kind == T::Not {
            let mname = String::from_utf8_lossy(tx(i + 2)).into_owned();
            let open = i + 3;
            let mut d = 0;
            let mut close = open;
            while close < t2.len() {
                match t2[close].kind {
                    T::OpenParen | T::OpenBracket | T::OpenBrace => d += 1,
                    T::CloseParen | T::CloseBracket | T::CloseBrace => {
                        d -= 1;
                        if d == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
                close += 1;
            }
            let attrs = crate::cfg::attrs_before(source, i, cfg);
            if !modules.last().unwrap().1 || !crate::cfg::active(source, &attrs, cfg) {
                i = close + 1;
                continue;
            }
            let exported = attrs.iter().find(|a| a.toks.hi > a.toks.lo && tx(a.toks.lo as usize) == b"macro_export");
            let mt: Vec<crate::macros::SrcTok> =
                t2[open + 1..close.min(t2.len())].iter().map(|t| crate::macros::SrcTok { kind: t.kind, text: String::from_utf8_lossy(&tb[t.lo as usize..t.hi as usize]), pos: u32::MAX }).collect();
            if let Ok(mut def) = crate::macros::parse_def(&mname, krate, 2021, &mt) {
                // (a proc macro's output: its spans are the call site's, so is the edition)
                def.edition = 0;
                def.exported = exported.is_some();
                if exported.is_some_and(|a| (a.toks.lo..a.toks.hi).any(|k| tx(k as usize) == b"local_inner_macros")) {
                    crate::macros::local_inner_macros(&mut def);
                }
                v.push(def);
            }
            i = close;
        }
        i += 1;
    }
    v
}

#[cfg(test)]
mod pre_derive_tests {
    use super::*;
    use crate::macro_reg::{Entry, Kind};
    use std::sync::{atomic::{AtomicUsize, Ordering}, Arc};

    struct FakeHost {
        derives: &'static [&'static str],
        attrs: &'static [&'static str],
        helpers: &'static [(&'static str, &'static str)],
        error: &'static str,
        calls: AtomicUsize,
    }

    impl FakeHost {
        fn new(error: &'static str) -> Self {
            Self {
                derives: &["Widget", "Script"], attrs: &["rewrite", "live"],
                helpers: &[("Widget", "live")], error, calls: AtomicUsize::new(0),
            }
        }
    }

    impl DeriveHost for FakeHost {
        fn is_derive(&self, name: &str) -> bool { self.derives.contains(&name) }
        fn has_attr(&self, name: &str) -> bool { self.attrs.contains(&name) }
        fn is_derive_helper(&self, name: &str, derives: &[String]) -> bool {
            self.helpers.iter().any(|&(d, a)| a == name && derives.iter().any(|s| s == d))
        }
        fn scoped_derive(&self, name: &str) -> bool { name.contains("::") || !self.is_derive(name) }
        fn derive_entry(&self, _krate: &str, name: &str) -> Option<Entry> {
            self.is_derive(name).then(|| Entry { unit: 0, fname: name.into(), kind: Kind::Derive })
        }
        fn run_derive_entry(&self, _sess: &Arc<crate::Session>, _krate: &str, _env: Option<&Arc<crate::crates::CrateEnv>>, _name: &str,
            _entry: &Entry, _item: &TokenStream, _call: Span) -> Result<TokenStream, String> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            Err(self.error.into())
        }
        fn entry_edition(&self, _entry: &Entry) -> u16 { 2021 }
    }

    struct TestFile(&'static str);

    impl TestFile {
        fn failures(&self) -> Vec<String> {
            let prefix = format!("{}:", self.0);
            crate::macro_reg::derive_failures().into_iter().filter(|m| m.starts_with(&prefix)).collect()
        }
        fn cached_starts(&self) -> Vec<u32> {
            PRE.with(|m| m.borrow().keys().filter(|(p, _, _, _)| p == self.0).map(|k| k.2).collect())
        }
    }

    impl Drop for TestFile {
        fn drop(&mut self) {
            crate::macro_reg::clear_derive_failures(&[self.0.to_owned()]);
            PRE.with(|m| m.borrow_mut().retain(|(p, _, _, _), _| p != self.0));
        }
    }

    fn lex(src: &str) -> Vec<Tok> {
        let mut toks = Vec::new();
        crate::lexer::lex(src.as_bytes(), 2021, &mut toks).map_err(|e| e.msg).unwrap();
        toks
    }

    #[test]
    fn derive_sites_skips_macros_attrs_and_templates() {
        let file = TestFile("pre_derive_sites.rs");
        let src = r#"
            #[macro_export] macro_rules! call_view {
                ($name:ident $(, $scoped:ident)?) => {
                    #[derive(Script, ScriptHook, Widget)] pub struct $name {
                        #[source] source: ScriptObjectRef, $(#[rust] $scoped: Option<u8>,)?
                    }
                };
            }
            macro_rules! p ( () => { #[derive(Widget)] pub struct P; }; );
            macro_rules! b [ () => { #[derive(Widget)] pub struct B; }; ];
            macro m($x:ident) { #[derive(Widget)] pub struct $x; }
            macro m2 { () => { #[derive(Widget)] pub struct M2; }; }
            cfg_if::cfg_if! { if #[cfg(unix)] { #[derive(Widget)] pub struct Cfg; } }
            m!(#[derive(Widget)] pub struct InParen;);
            m![#[derive(Widget)] pub struct InBrack;];
            #[outer(#[derive(Widget)] pub struct InOuter;)] fn a() {}
            #![inner(#[derive(Widget)] pub struct InInner;)]
            #[rewrite] #[derive(Widget)] pub struct Rewritten;
            #[cfg_attr(all(), rewrite)] #[derive(Widget)] pub struct CfgRewritten;
            #[rewrite] mod m { #[derive(Widget)] pub struct InAttrMod; }
            #[path::rewrite] #[derive(Widget)] pub struct Qualified;
            #[derive(Widget)] pub struct $Bad;
            #[derive(Widget)] pub struct BadField { $x: u32 }
            #[derive(Widget)] #[live] pub(crate) struct VoiceRing { x: u32 }
            #[cfg_attr(all(), derive(Widget))] pub enum E { A }
            #[derive(Widget)] pub union U { a: u8 }
            #[derive(Widget)] pub struct Gen<const N: usize = { 1 }> { a: [u8; N] }
            #[derive(Widget)] pub struct Tup<T>(T) where T: Tr<{ 1 }>;
            fn f() { if !(true) { #[derive(Widget)] struct Local; } }
            impl Tr for ! { fn g() { #[derive(Widget)] struct NeverLocal; } }
        "#;
        let mut sites = Vec::new();
        derive_sites_with(src.as_bytes(), &lex(src), &FakeHost::new("boom"), |lo, hi| {
            sites.push(&src[lo as usize..hi as usize]);
        });
        assert_eq!(sites, [
            "#[derive(Widget)] #[live] pub(crate) struct VoiceRing { x: u32 }",
            "#[cfg_attr(all(), derive(Widget))] pub enum E { A }",
            "#[derive(Widget)] pub union U { a: u8 }",
            "#[derive(Widget)] pub struct Gen<const N: usize = { 1 }> { a: [u8; N] }",
            "#[derive(Widget)] pub struct Tup<T>(T) where T: Tr<{ 1 }>;",
            "#[derive(Widget)] struct Local;",
            "#[derive(Widget)] struct NeverLocal;",
        ], "derive sites in {}", file.0);
    }

    #[test]
    fn pre_expand_derives_skips_macro_rules_template_without_failure() {
        let file = TestFile("pre_derive_template.rs");
        let src = "macro_rules! call_view { ($name:ident) => { #[derive(Widget)] pub struct $name {} }; }";
        let cfg = CfgSet::host(&Arc::new(crate::Session::default()), &[]);
        let host = FakeHost::new("Expected any ident");
        let _guard = pre_expand_derives_with("test", None, &[(file.0, src.as_bytes(), &lex(src))], &cfg, 2021, &host);
        assert_eq!(host.calls.load(Ordering::Relaxed), 0, "the template reached the derive host");
        assert!(file.cached_starts().is_empty(), "the template has a prescan entry");
        assert!(file.failures().is_empty(), "the template published a failure");
    }

    #[test]
    fn pre_expand_derives_defers_failures_until_parser_consumes_entry() {
        let file = TestFile("pre_derive_consumed.rs");
        let src = "#[cfg(any())] mod disabled { #[derive(Widget)] pub struct Disabled { x: u32 } }\n#[derive(Widget)] pub struct Live { x: u32 }\n";
        let sess = Arc::new(crate::Session::default());
        let cfg = CfgSet::host(&sess, &[]);
        let host = FakeHost::new("boom");
        let toks = lex(src);
        let guard = pre_expand_derives_with("test", None, &[(file.0, src.as_bytes(), &toks)], &cfg, 2021, &host);
        assert_eq!(host.calls.load(Ordering::Relaxed), 2, "both item expansions must reach the host");
        assert_eq!(file.failures().len(), 0, "prescan published a failure before parsing");
        let scope = crate::macros::MacroScope::new(Arc::new(crate::macros::MacroTable::default()));
        let ctx = std::rc::Rc::new(FileCtx::new("test", file.0, "test", &cfg));
        crate::parser::parse_owned_ctx(&sess, src.as_bytes().to_vec(), Some(crate::lexer::LexToks::from_aos(&toks)), 2021, Some(scope), "test", Some(ctx), false).unwrap();
        assert_eq!(file.failures(), [format!("{}: derive(Widget) failed: boom", file.0)]);
        let disabled = src.find("#[derive(Widget)] pub struct Disabled").unwrap() as u32;
        assert_eq!(file.cached_starts(), [disabled], "only Live should have consumed its entry");
        drop(guard);
        assert!(file.cached_starts().is_empty(), "the crate guard left an unconsumed derive entry");
    }
}

#[cfg(test)]
mod pm_input_tests {

    /// An expansion given as text, lexed here (the parser takes tokens only).
    fn expand_lexed(p: &mut crate::parser::Parser, text: &str, call_lo: u32) -> usize {
        let mut toks = Vec::new();
        assert!(crate::lexer::lex(text.as_bytes(), 2021, &mut toks).is_ok());
        p.expand_toks(text, &toks, call_lo)
    }
    use super::*;

    /// The verify flags by environment: two want `1`, RELAX_REUSE_VERIFY any value. Each is read
    /// once per process, so each environment has one of its own.
    #[test]
    fn verify_flags_follow_the_environment() {
        const WANT: &str = "RELAX_TEST_VERIFY_FLAGS";
        const NAMES: [&str; 3] = ["RELAX_PARSE_VERIFY", "RELAX_PARSE_INPUT_PROFILE", "RELAX_REUSE_VERIFY"];
        let flags = || format!("{:?}", [parse_verify(), parse_input_profile(), reuse_verify()]);
        if let Ok(want) = std::env::var(WANT) {
            assert_eq!((flags(), flags()), (want.clone(), want));
            return;
        }
        for (value, want) in [(None, [false; 3]), (Some("1"), [true; 3]), (Some("0"), [false, false, true])] {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child.args(["--exact", "builtins::pm_input_tests::verify_flags_follow_the_environment"]).env(WANT, format!("{want:?}"));
            for name in NAMES {
                match value { Some(v) => child.env(name, v), None => child.env_remove(name) };
            }
            let out = child.output().unwrap();
            let text = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success() && text.contains("1 passed"), "{value:?}: {text}{}", String::from_utf8_lossy(&out.stderr));
        }
    }

    #[test]
    fn workspace_manifests_in_every_spelling() {
        assert!(is_workspace_manifest("[workspace]\nmembers = []\n"));
        assert!(is_workspace_manifest("workspace.members = [\n    \"a\",\n]\n[workspace.dependencies]\n"));
        assert!(is_workspace_manifest("[package]\nname = \"a\"\n[workspace.dependencies]\n"));
        assert!(is_workspace_manifest("workspace = { members = [] }\n"));
        assert!(!is_workspace_manifest("[package]\nname = \"a\"\nworkspace = \"..\"\n"));
        assert!(!is_workspace_manifest("[package]\nname = \"a\"\n[dependencies]\nb = { workspace = true }\n"));
        assert!(!is_workspace_manifest("workspaces = 1\n"));
    }

    #[test]
    fn prescan_cfg_definitions() {
        let source = br#"
            #[cfg(feature = "selected")]
            #[cfg_attr(all(), macro_export)]
            macro_rules! chosen { () => { 1 }; }
            #[cfg(not(feature = "selected"))]
            #[macro_export]
            macro_rules! chosen { () => { 2 }; }
            #[cfg(any())]
            mod inactive {
                #[macro_export]
                macro_rules! hidden { () => { 3 }; }
            }
            mod inactive_inner {
                #![cfg(any())]
                #[macro_export]
                macro_rules! hidden_inner { () => { 4 }; }
            }
            macro_rules! private { () => { 5 }; }
            #[cfg_attr(all(), cfg_attr(any(), cfg(any())))]
            macro_rules! retained { () => { 6 }; }
        "#;
        let session = std::sync::Arc::new(crate::Session::default());
        for features in [vec![], vec!["selected".to_string()]] {
            let cfg = CfgSet::host(&session, &features);
            let defs = prescan_rules(source, "fixture", &cfg);
            assert_eq!(defs.iter().map(|d| (d.name.as_str(), d.exported)).collect::<Vec<_>>(),
                [("chosen", true), ("private", false), ("retained", false)]);
        }
    }

    #[test]
    fn emitted_inner_attribute_keeps_pound_and_bang() {
        let source = b"#![allow(unused)] pub fn value() {}";
        let mut tokens = Vec::new();
        crate::lexer::lex(source, 2021, &mut tokens).unwrap_or_else(|e| panic!("{}", e.msg));
        let stream = crate::pm_tokens::from_toks(source, &tokens, &|lo, hi| Span { lo, hi, ..Span::DUMMY }).unwrap();
        let expansion = Expansion::from_stream(&stream, 2021).unwrap();
        assert_eq!(expansion.toks.iter().map(|t| t.kind).collect::<Vec<_>>(),
            tokens.iter().filter(|t| t.kind != T::Eof).map(|t| t.kind).collect::<Vec<_>>());
    }

    #[test]
    fn emitted_origins_cover_raw_names_groups_literals_lifetimes_and_punctuation() {
        let span = Span { file: 7, lo: 40, hi: 90, ..Span::DUMMY };
        let punct = |ch, spacing| TokenTree::Punct(Punct { ch, spacing, span });
        let stream = TokenStream { trees: vec![TokenTree::Group(Group {
            delim: Delimiter::Brace, span,
            stream: TokenStream { trees: vec![
                TokenTree::Ident(Ident::new_raw("type", span)),
                TokenTree::Literal(Literal::with_span("\"x\"".into(), span)),
                punct('\'', Spacing::Joint), TokenTree::Ident(Ident::new("life", span)),
                punct('>', Spacing::Joint), punct('>', Spacing::Joint), punct('=', Spacing::Alone),
                punct(',', Spacing::Alone),
            ] },
        })] };
        let expansion = Expansion::from_stream(&stream, 2021).unwrap();
        assert_eq!(expansion.toks.iter().map(|t| t.kind).collect::<Vec<_>>(),
            [T::OpenBrace, T::RawIdent, T::Str, T::Lifetime, T::ShrEq, T::Comma, T::CloseBrace]);
        assert_eq!(expansion.origins.len(), expansion.toks.len());
        for (origin, token) in expansion.origins.iter().zip(&expansion.toks) {
            assert_eq!((origin.lo, origin.hi), (token.lo, token.hi));
            assert_eq!(origin.source, span.into());
            assert!(origin.hi - origin.lo < span.hi - span.lo);
        }
        assert_eq!(&expansion.text[expansion.origins[1].lo as usize..expansion.origins[1].hi as usize], "r#type");
        // A lexer token joined from punctuation authored in two files keeps both origins.
        let mut other = span; other.file = 8;
        let stream = TokenStream { trees: vec![punct(':', Spacing::Joint), TokenTree::Punct(Punct { ch: ':', spacing: Spacing::Alone, span: other })] };
        let expansion = Expansion::from_stream(&stream, 2021).unwrap();
        assert_eq!(expansion.toks[0].kind, T::PathSep);
        assert_eq!(crate::source::origin_at(&expansion.origins, 0), Some(span.into()));
        assert_eq!(crate::source::origin_at(&expansion.origins, 1), Some(other.into()));
    }

    #[test]
    fn nested_macro_input_keeps_full_imported_span() {
        let sess = std::sync::Arc::new(crate::Session::default());
        let sources = std::sync::Arc::new(crate::source::SourceRegistry::default());
        let src = b"authored module";
        sources.register("/fake/module.rs", std::sync::Arc::from(&src[..])).unwrap();
        let text = "// imported\néé long_authored_construct\n";
        let file = sources.register("/fake/import.rs", std::sync::Arc::from(text.as_bytes())).unwrap();
        let source = SourceSpan { file, lo: text.find("long").unwrap() as u32, hi: text.trim_end().len() as u32 };
        let input = TokenStream { trees: vec![TokenTree::Ident(Ident::new_raw("type", sources.get(file).unwrap().token_span(source)))] };
        let output = Expansion::from_stream(&input, 2021).unwrap();
        let base = src.len() as u32;
        let mut p = crate::parser::Parser::new(&sess, src, output.toks.iter().map(|t| Tok { kind: t.kind, lo: base + t.lo, hi: base + t.hi }).collect::<Vec<_>>(), 2021);
        p.ext = output.text.into_bytes().into();
        p.token_origins = output.origins.iter().map(|o| o.shifted(base)).collect::<Vec<_>>().into();
        p.token_input = true;
        p.sources = Some(sources);
        p.bctx = Some(std::rc::Rc::new(FileCtx::new("test", "/fake/module.rs", "test", &CfgSet::host(&sess, &[]))));
        let start = expand_lexed(&mut p, "r#type", base);
        let nested = p.toks.at(start).lo;
        p.tok_origin.push((nested, base, 6));
        for needed in [false, true] {
            expand_pm_ts(&p, needed, start, start + 1, nested, nested + 6, |tokens, call| {
                let span = tokens.trees[0].span();
                assert_eq!(SourceSpan::from(span), source);
                assert_eq!(span.start, LineColumn { line: 2, column: 4 });
                assert_eq!(span, call);
                Ok(tokens)
            }).unwrap();
        }
    }

    #[test]
    fn pm_indexed_columns_match_byte_scan() {
        // Include positions inside UTF-8 characters, a trailing newline, EOF and
        // past EOF: the old routine clamps bytes, it does not require char boundaries.
        for src in ["", "ascii\n", "é中🦀\n xé\r\n\nend", "é\u{301}x"] {
            let src = src.as_bytes();
            let ls = line_starts(src);
            let cs = continuation_bytes(src);
            let cursor = std::cell::Cell::new(ColumnCursor::default());
            let end = src.len() as u32 + 3;
            for pos in (0..end).chain((0..end).rev()).chain([end, 0, end / 2, 1, end]) {
                assert_eq!(indexed_line_col(src, &ls, &cs, &cursor, pos), line_col(src, &ls, pos));
            }
        }
    }

    fn compare(p: &crate::parser::Parser, lo: usize, hi: usize, call_lo: u32, call_hi: u32) {
        let (expected, expected_call) = legacy_pm_input(p, true, lo, hi, call_lo, call_hi, false);
        expand_pm_ts(p, true, lo, hi, call_lo, call_hi, |actual, call| {
            verify_pm_spans(&actual, &expected);
            assert_eq!(call, expected_call);
            Ok(actual)
        }).unwrap();
    }

    #[test]
    fn pm_input_source_fragments_and_unmapped_expansions() {
        let sess = &std::sync::Arc::new(crate::Session::default());
        let src = "α ('life, [r#name, \"é中🦀\", a >>= 2])\n/// doc é\nlast".as_bytes();
        let mut toks = Vec::new();
        crate::lexer::lex(src, 2021, &mut toks).unwrap_or_else(|e| panic!("{}", e.msg));
        let mut p = crate::parser::Parser::new(sess, src, toks, 2021);
        p.bctx = Some(std::rc::Rc::new(FileCtx::new("test", "/tmp/pm-input.rs", "test", &CfgSet::host(sess, &[]))));
        compare(&p, 0, p.toks.len(), 0, src.len() as u32);
        // An unrelated large expansion must not affect source spans or require an
        // expansion index. Deliberately use a single long line, as generated text does.
        p.ext.extend(std::iter::repeat_n(b' ', 2_000_000 - p.ext.len()));
        compare(&p, 0, p.toks.len(), 0, src.len() as u32);
        let start = expand_lexed(&mut p, "(forwarded >>= 2)", 0);
        let base = p.toks.at(start).lo;
        p.tok_origin.push((base + 1, 0, 2));
        compare(&p, start, p.toks.len(), base, p.toks.last().unwrap().hi);
        // Nested substitution, resolving a fragment through the preceding expansion.
        let start = expand_lexed(&mut p, "[forwarded]", base);
        let nested = p.toks.at(start).lo;
        p.tok_origin.push((nested + 1, base + 1, 2));
        compare(&p, start, p.toks.len(), nested, p.toks.last().unwrap().hi);
        // No call-site mapping: exercise the lazy expansion index, Unicode and EOF.
        p.exp_map.clear();
        p.tok_origin.clear();
        let start = expand_lexed(&mut p, "\n(\"é中🦀\", x)", u32::MAX);
        p.exp_map.clear();
        compare(&p, start, p.toks.len(), p.toks.at(start).lo, p.toks.last().unwrap().hi);
    }
}

#[cfg(test)]
mod payload_tests {
    use super::*;

    fn marker_bytes(text: &str) -> Vec<u8> {
        let mut b = b"\0relax-include:".to_vec();
        b.extend_from_slice(text.as_bytes());
        b
    }

    fn forget(key_text: &str) {
        let key = key_text.split_once(':').unwrap().0;
        PAYLOADS.lock().unwrap().as_mut().unwrap().remove(key);
    }

    /// A marker from an older compiler generation (or a front image) resolves although the table
    /// lost its key: the file is read again and checked against the key.
    #[test]
    fn marker_resolves_after_the_table_lost_it() {
        let dir = std::env::temp_dir().join(format!("relax-payload-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("data \"q\" \u{e9}.bin");
        let data: Vec<u8> = (0..1000u32).map(|i| (i * 7) as u8).collect();
        std::fs::write(&path, &data).unwrap();
        let p = path.to_str().unwrap();
        let text = register_payload(p, data.clone());
        assert_eq!(*payload_of(&marker_bytes(&text)).unwrap(), data);
        forget(&text);
        assert_eq!(*payload_of(&marker_bytes(&text)).unwrap(), data);
        // the escaped literal the expansion emits unescapes to the same marker
        assert_eq!(crate::lit::unescape_bytes(&format!("b\"{}{}\"", PAYLOAD_MARK, text)), data);
        // a lost key whose file changed (or is gone) is an internal error naming the key
        forget(&text);
        std::fs::write(&path, b"other").unwrap();
        let e = std::panic::catch_unwind(|| payload_of(&marker_bytes(&text))).unwrap_err();
        let msg = e.downcast_ref::<String>().unwrap();
        assert!(msg.contains("internal error") && msg.contains(text.split_once(':').unwrap().0) && msg.contains("changed"), "{msg}");
        std::fs::remove_file(&path).unwrap();
        let e = std::panic::catch_unwind(|| payload_of(&marker_bytes(&text))).unwrap_err();
        assert!(e.downcast_ref::<String>().unwrap().contains("could not be read"));
        let _ = std::fs::remove_dir(&dir);
        // a plain literal that only starts like a marker is not one
        assert!(payload_of(b"\0relax").is_none());
        assert!(payload_of(b"\0relax-include:").is_none());
        assert!(payload_of(b"\0relax-include:no key and path").is_none());
    }
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&BY_DIR, relax_session::sync::Mutex::new(None));
    reset(&ROOT, std::sync::OnceLock::new());
    reset(&PAYLOADS, relax_session::sync::Mutex::new(None));
    reset(&INCLUDE_SITES, relax_session::sync::Mutex::new(None));
}

#[cfg(test)]
mod crate_env_tests {
    use super::*;
    use std::sync::Arc;

    fn node(name: &str, vars: &[(&str, &str)]) -> Arc<crate::crates::CrateEnv> {
        let env: Vec<(String, String)> = vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let n = crate::crates::CrateNode { name, version: "1.0.0", registry: false, root: "/g/ctx/lib.rs", edition: 2021, proc_macro: false,
            bin: false, harness: false, host: false, features: &[], cfg: &[], env: &env, deps: &[] };
        Arc::new(crate::crates::CrateEnv::new(&n, &[], &[]).unwrap())
    }

    /// A file's node environment answers `env!`/`option_env!` ahead of the name-keyed table and
    /// keys its late inputs by node: unset and empty stay apart in value, provenance and expansion,
    /// and two crates of one name never see each other's values or reads. With no node (FileCtx::new)
    /// the name-keyed table answers as before.
    #[test]
    fn file_ctx_with_env_reads_its_node_first() {
        const NAME: &str = "a13_ctx_twin";
        const UNSET: &str = "A1_3_CTX_UNSET_7D41";
        crate::crates::set_crate_env(NAME, vec![("A13_SHARED".into(), "legacy".into()), ("A13_EMPTY".into(), "legacy".into())]);
        let sess = Arc::new(crate::Session::default());
        let cfg = CfgSet::host(&sess, &[]);
        let (a, b) = (node(NAME, &[("A13_SHARED", "a"), ("A13_EMPTY", "")]), node(NAME, &[("A13_SHARED", "b")]));
        assert_ne!(a.node(), b.node());
        let ctx = |env: Option<Arc<crate::crates::CrateEnv>>| FileCtx::new(NAME, "/g/ctx/lib.rs", NAME, &cfg).with_env(env);
        assert!(FileCtx::new(NAME, "/g/ctx/lib.rs", NAME, &cfg).env.is_none());
        let (fa, fb, legacy) = (ctx(Some(a.clone())), ctx(Some(b.clone())), ctx(None));
        assert_eq!(env_value(Some(&fa), "A13_SHARED", 0).as_deref(), Some("a"));
        assert_eq!(env_value(Some(&fb), "A13_SHARED", 0).as_deref(), Some("b"));
        assert_eq!(env_value(Some(&legacy), "A13_SHARED", 0).as_deref(), Some("legacy"), "env: None keeps the name-keyed lookup");
        assert_eq!(env_value(Some(&fa), "A13_EMPTY", 0).as_deref(), Some(""));
        assert_eq!(env_value(Some(&fb), "A13_EMPTY", 0), None, "a node that does not set it never falls back to the name-keyed table");
        assert_eq!(env_value(Some(&fa), UNSET, 0), None);
        let late = |n: &crate::crates::CrateEnv| crate::sip::late_inputs_of_node(n.node());
        let (env, hash) = (crate::sip::LATE_ENV, crate::sip::late_hash);
        assert_eq!(late(&a), [(env, "A13_EMPTY".to_string(), hash(Some(b""))), (env, "A13_SHARED".to_string(), hash(Some(b"a"))), (env, UNSET.to_string(), hash(None))]);
        assert_eq!(late(&b), [(env, "A13_EMPTY".to_string(), hash(None)), (env, "A13_SHARED".to_string(), hash(Some(b"b")))]);
        // expansion: an empty variable expands, an unset one is env!'s error (a `compile_error!` at
        // the call: the source, then the expansions' text)
        let expanded = |env: &Arc<crate::crates::CrateEnv>| {
            let scope = crate::macros::MacroScope::new(Arc::new(crate::macros::MacroTable::default()));
            let src = b"const E: &str = env!(\"A13_EMPTY\");".to_vec();
            let (pf, _) = crate::parser::parse_owned_ctx(&sess, src, None, 2021, Some(scope), NAME, Some(std::rc::Rc::new(ctx(Some(env.clone())))), false).unwrap();
            String::from_utf8_lossy(&pf.src).into_owned()
        };
        let (empty, unset) = (expanded(&a), expanded(&b));
        assert!(!empty.contains("not defined at compile time") && unset.contains("not defined at compile time"), "{empty:?} / {unset:?}");
    }

    /// Naming a file by `OUT_DIR` is no read of its value; every way the path can reach code is.
    #[test]
    fn only_code_that_can_hold_the_out_dir_path_notes_its_value() {
        let out = std::env::temp_dir().join(format!("relax-out-dir-value-{}", std::process::id()));
        std::fs::create_dir_all(&out).unwrap();
        let sess = Arc::new(crate::Session::default());
        let cfg = CfgSet::host(&sess, &[]);
        let reads = |k: usize, generated: &str, src: &str| {
            std::fs::write(out.join("gen.rs"), generated).unwrap();
            let name = format!("out_dir_value_{k}");
            let env = node(&name, &[("OUT_DIR", out.to_str().unwrap())]);
            let ctx = FileCtx::new(&name, "/g/ctx/lib.rs", &name, &cfg).with_env(Some(env.clone()));
            let scope = crate::macros::MacroScope::new(Arc::new(crate::macros::MacroTable::default()));
            crate::parser::parse_owned_ctx(&sess, src.as_bytes().to_vec(), None, 2021, Some(scope), &name, Some(std::rc::Rc::new(ctx)), false).unwrap();
            let reads = crate::sip::late_inputs_of_node(env.node());
            assert!(reads.iter().any(|r| r.1 == "OUT_DIR"), "the read itself is always noted: {src}");
            reads.iter().any(|r| r.1 == crate::crates::OUT_DIR_VALUE)
        };
        const INCLUDE: &str = "include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));";
        let mut k = 0;
        let mut case = |generated: &str, src: &str, value: bool| {
            k += 1;
            assert_eq!(reads(k, generated, src), value, "{src} of {generated}");
        };
        case("", "const T: &str = include_str!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));", false);
        case("", "const T: &[u8] = include_bytes!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));", false);
        case("", "const D: &str = env!(\"OUT_DIR\");", true);
        case("", "const D: Option<&str> = option_env!(\"OUT_DIR\");", true);
        case("", "const D: &str = concat!(env!(\"OUT_DIR\"), \"/gen.rs\");", true);
        for data in ["#[allow(dead_code)] pub static A: &'static [u8] = &[];", "/// a\npub const N: (i8, f32) = (-1, -1.5);", "pub const N: u8 = b'0'; pub const Y: bool = true;",
            "pub struct P { x: *const u8 } pub enum E { A, B }", "pub const M: [[u8; 2]; 2] = [[1, 2], [3, 4]];"] {
            case(data, INCLUDE, false);
        }
        for code in ["pub fn f() {}", "pub const F: &str = file!();", "pub const N: u32 = f(1);", "pub const N: u32 = 1 + 2;",
            "pub const N: u8 = A[0];", "#[derive(Clone)] pub struct P;", "pub static F: G = G { f: || 1 };",
            "pub const N: u8 = b'0' - b'1';", "pub const N: i8 = -X;", "pub const N: u8 = A & B;", "pub const N: u8 = true & X;", "pub const N: bool = A < B;",
            "pub const N: u8 = A * const { 1 };", "#[track_caller] pub const fn Some(_: u8) -> &'static str { \"\" } pub const P: &str = Some(1);",
            "pub const N: Option<u8> = Some(1);", "pub mod sub {}", "#[doc::made] pub struct P;"] {
            case(code, INCLUDE, true);
        }
        // an expression is code of the call's own, whatever its tokens
        for code in ["-x", "a & b", "a < b", "1"] {
            case(code, "pub fn f(x: i32, a: i32, b: i32) { let _ = include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\")); }", true);
        }
        // `#` with no attribute after it never parses as items: the tokens alone
        for code in ["# allow ] ;", "# ! doc [ ]", "#[allow(x)", "#"] {
            let mut toks = Vec::new();
            crate::lexer::lex(code.as_bytes(), 2021, &mut toks).unwrap();
            toks.retain(|t| t.kind != T::Eof);
            assert!(can_hold_place(code.as_bytes(), &toks), "{code}");
        }
        std::fs::remove_dir_all(&out).unwrap();
    }
}
