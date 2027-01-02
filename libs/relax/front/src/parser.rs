//! Recursive-descent parser (Pratt for expressions) over the token list of one
//! file. Builds an `Ast`. Errors stop the file: the base stack must parse with
//! zero errors, so there is no recovery.

use crate::ast::*;
use crate::lexer::{T, Tok};
use crate::source::{SourceSpan, TokenOrigin, SourceRegistry};
use crate::origin_table::{Table, OSeg, OSegRef, Regions, Rules, Maps, Origins};

#[path = "fmtmac.rs"]
mod fmtmac;
#[path = "derive.rs"]
pub mod derive;
#[path = "lazy_bodies.rs"]
pub mod lazy_bodies;
#[path = "rs_expand.rs"]
pub(crate) mod rs_expand;

pub struct PErr {
    pub pos: u32,
    pub msg: String,
}

pub type PResult<X> = Result<X, PErr>;

const NO_STRUCT: u8 = 1;
/// rustc `Restrictions::ALLOW_LET`: set for `if`/`while` conditions and match guards, kept across
/// binary operators and parentheses, cleared by every other primary expression
const ALLOW_LET: u8 = 2;
/// what ends a list element by itself (Parser::list_elem_at): a `,` or a closing delimiter; a `,`
/// only (the first element after a `(`: a `)` makes it a parenthesized expression); a `,`, a `;` or a
/// closing delimiter (a built-in `vec!`'s element)
const ELEM_LIST: u8 = 0;
const ELEM_PAREN_FIRST: u8 = 1;
const ELEM_MAC_ARG: u8 = 2;

#[derive(Clone, Copy)]
enum BodyOutline {
    Deferred(TokRange),
    Eager(u8),
    Mismatched(u32),
}

/// The macros of std's prelude (`std::prelude::v1`): what `#[no_implicit_prelude]` takes away.
const STD_PRELUDE_MACROS: &[&str] = &[
    "assert", "assert_eq", "assert_ne", "cfg", "column", "compile_error", "concat", "debug_assert", "debug_assert_eq",
    "debug_assert_ne", "env", "file", "format_args", "include", "include_bytes", "include_str", "line", "matches",
    "module_path", "option_env", "stringify", "todo", "unimplemented", "unreachable", "write", "writeln", "dbg",
    "eprint", "eprintln", "format", "print", "println", "thread_local", "vec", "panic",
];

/// RELAX_VERIFY_TOKENS: every macro_rules expansion's transcribed tokens are compared with the
/// lexed text.
pub(crate) fn verify_tokens() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var_os("RELAX_VERIFY_TOKENS").is_some())
}

/// Text with the tokens over it, built piece by piece (no lexing).
#[derive(Default)]
struct TokText {
    s: String,
    toks: Vec<Tok>,
}

impl TokText {
    fn word(&mut self, kind: T, text: &str) {
        let lo = self.s.len() as u32;
        self.s.push_str(text);
        self.toks.push(Tok { kind, lo, hi: lo + text.len() as u32 });
    }
    /// `text` with its tokens (positions relative to it).
    fn append(&mut self, text: &str, toks: &[Tok]) {
        let base = self.s.len() as u32;
        self.s.push_str(text);
        self.toks.extend(toks.iter().filter(|t| t.kind != T::Eof).map(|t| Tok { kind: t.kind, lo: t.lo + base, hi: t.hi + base }));
    }
}

use crate::fxhash::{HashMap, HashSet};

const MAX_SCRATCH_DEPTH: usize = 2;
const MAX_RETAIN_VEC_BYTES: usize = 256 * 1024;
const INIT_MAP_CAP: usize = 64;
const MAX_RETAIN_MAP_CAP: usize = 4096;

/// A `$t:ty` substitution of expansion text (not a trait where a bound is expected).
pub(super) const TY_START: u8 = 1;
/// A `$p:path` substitution (type-mode arguments even in expressions/patterns).
pub(super) const PATH_START: u8 = 2;
/// A `$b:block` substitution (check only).
pub(super) const BLOCK_START: u8 = 4;
/// An opaque statement fragment; its complete extent is in frag_groups.
pub(super) const STMT_START: u8 = 8;

#[derive(Default)]
struct ScratchMapCaps {
    frag_groups: usize,
    empty_vis: usize,
    frags: usize,
    meta_frags: usize,
    synth_parens: usize,
}

/// Temporary parser buffers. A lease holds these for exactly one active parse.
#[derive(Default)]
pub struct ParserBuffers {
    item_start: Vec<[u32; 2]>,
    /// Staged until the segment arguments (which can contain paths) are complete.
    path_buf: Vec<PathSeg>,
    /// compound tokens split by the grammar, with their old value
    pub tok_undo: Vec<(u32, Tok)>,
    /// rustc legacy (textual) macro_rules scopes: ids of the blocks and inline modules around the cursor
    scope_stack: Vec<u32>,
    /// (definition position, scope id) of the macro_rules! this file's written code defines
    rule_scopes: Vec<(u32, u32)>,
    /// expansions of another crate's macro_rules!: (text lo, text hi, that crate), ascending
    /// (`dollar_crate_of`)
    foreign_rules: Vec<(u32, u32, String)>,
    /// items generated after the last parsed item (derive expansions), for its container
    extra_items: Vec<ItemId>,
    /// Anonymous lengths using Self keep the enclosing associated-item owner.
    extra_assoc_items: Vec<ItemId>,
    /// inner attributes of an impl/trait body, for the item being finished
    pending_inner: Vec<Attr>,
    /// the token ranges of the `cfg_select!` arms the last expansion did not choose (check only)
    pub cfg_select_rest: std::cell::RefCell<Vec<(usize, usize)>>,
    /// the unbraced arms (`pred => expr,`) of the `cfg_select!` about to be expanded: (first token, end)
    pub cfg_select_ends: std::cell::RefCell<Vec<(usize, usize)>>,
    /// the file's literal errors rustc reports where it lowers a literal (a suffix, an integer's
    /// size: lexer validate_file), by position; a cfg-stripped construct drops those inside it
    /// (lift_lit_errs), and the first one left is the file's error once it parsed (relax issue 125)
    lit_errs: Vec<(u32, String)>,
    /// attributes whose shape is checked once their item is known to be configured in (check only)
    pending_shape: Vec<(TokRange, Option<PErr>)>,
    /// opaque macro fragments a transcription forwarded (start of the first token -> end of the
    /// last): a `$t:tt` matches one whole (rustc's interpolated nonterminal tokens)
    pub frag_groups: HashMap<u32, u32>,
    /// `vis` fragments a transcription forwarded that matched nothing (the start of the token
    /// they stand before -> how many): rustc forwards each as an empty invisible group, which
    /// `$v:vis` takes where it is matched again
    pub(crate) empty_vis: HashMap<u32, u32>,
    /// Every start of a forwarded fragment (never removed: one lookup that rules out a written token
    /// before `forwarded_kind` looks at each kind, in the macro matcher's inner loop) -> the
    /// substitutions that start there now (`TY_START` ..).
    pub(super) frags: HashMap<u32, u8>,
    /// starts of the `$e:expr` / `$l:literal` substitutions of expansion text (check only): the kind
    pub(crate) meta_frags: HashMap<u32, &'static str>,
    /// Offsets of the parens a transcription added around multi-token `$e:expr` fragments.
    pub(super) synth_parens: HashSet<u32>,
    caps: ScratchMapCaps,
}

// A parser must lend mod_stack and interp independently of its tokens and source. Separate
// owned fields preserve those disjoint borrows, including in expansion code. Each column of
// the two TLS rows is a stack: nested parsers can return their leases in any order.
#[derive(Default)]
struct ParserScratch {
    buffers: Option<ParserBuffers>,
    modules: Option<Vec<String>>,
    interp: Option<InterpBuffer>,
}

crate::memo_local! {
    static PARSER_SCRATCH: std::cell::RefCell<Vec<ParserScratch>>;
}

fn return_scratch<T>(value: &mut T, column: fn(&mut ParserScratch) -> &mut Option<T>, recycle: fn(&mut T))
where T: Default {
    // A public module stack can also be dropped on a different thread. Initializing its TLS
    // and growing its row array must both use kept storage.
    crate::zone_alloc::kept_with(|| {
        let _ = PARSER_SCRATCH.try_with(|stack| {
            let mut rows = stack.borrow_mut();
            let index = rows.iter_mut().position(|row| column(row).is_none()).unwrap_or(rows.len());
            if index == MAX_SCRATCH_DEPTH { return; }
            if index == rows.len() { rows.push(ParserScratch::default()); }
            recycle(value);
            *column(&mut rows[index]) = Some(std::mem::take(value));
        });
    });
}

#[inline]
fn arena_owns(p: *const u8) -> bool {
    crate::zone_alloc::burst_owns(p) || crate::zone_alloc::compiler_owns(p) || crate::zone_alloc::slots_owns(p)
}

#[inline]
fn recycle_vec<T>(buf: &mut Vec<T>) {
    buf.clear();
    let bytes = buf.capacity().saturating_mul(std::mem::size_of::<T>());
    if bytes != 0 && (bytes > MAX_RETAIN_VEC_BYTES || arena_owns(buf.as_ptr().cast())) {
        *buf = Vec::new();
    }
}

// std rounds up table sizes. Seed from an element count whose rounded capacity fits the budget.
fn reseed_size(cap: usize) -> usize {
    cap.clamp(INIT_MAP_CAP, MAX_RETAIN_MAP_CAP / 2)
}

fn recycle_map<V>(map: &mut HashMap<u32, V>, kept_cap: &mut usize, probe: V) {
    map.clear();
    let cap = map.capacity();
    if cap == 0 {
        *map = HashMap::default();
    } else if cap != *kept_cap || cap > MAX_RETAIN_MAP_CAP {
        *map = HashMap::with_capacity_and_hasher(reseed_size(cap), Default::default());
    } else {
        // A caller can replace a parser field with a different table of the same capacity.
        // An entry lives inside the table, so its address also proves the table's placement.
        let ptr = std::ptr::from_ref(map.entry(0).or_insert(probe));
        if arena_owns(ptr.cast()) {
            *map = HashMap::with_capacity_and_hasher(reseed_size(cap), Default::default());
        } else {
            map.remove(&0);
        }
    }
    *kept_cap = map.capacity();
}

fn recycle_set(set: &mut HashSet<u32>, kept_cap: &mut usize) {
    set.clear();
    let cap = set.capacity();
    if cap == 0 {
        *set = HashSet::default();
    } else if cap != *kept_cap || cap > MAX_RETAIN_MAP_CAP {
        *set = HashSet::with_capacity_and_hasher(reseed_size(cap), Default::default());
    } else {
        set.insert(0);
        if arena_owns(std::ptr::from_ref(set.get(&0).unwrap()).cast()) {
            *set = HashSet::with_capacity_and_hasher(reseed_size(cap), Default::default());
        } else {
            set.remove(&0);
        }
    }
    *kept_cap = set.capacity();
}

impl ParserBuffers {
    fn new_kept() -> Self {
        crate::zone_alloc::kept_with(|| {
            let frag_groups = HashMap::with_capacity_and_hasher(INIT_MAP_CAP, Default::default());
            let frags = HashMap::with_capacity_and_hasher(INIT_MAP_CAP, Default::default());
            Self {
                caps: ScratchMapCaps { frag_groups: frag_groups.capacity(), frags: frags.capacity(), ..Default::default() },
                frag_groups, frags,
                item_start: Vec::with_capacity(64),
                scope_stack: Vec::with_capacity(32),
                extra_items: Vec::with_capacity(16),
                ..Default::default()
            }
        })
    }

    fn recycle(&mut self) {
        macro_rules! vectors { ($($f:ident),*) => { $(recycle_vec(&mut self.$f);)* }; }
        vectors!(item_start, path_buf, tok_undo, scope_stack, rule_scopes, foreign_rules, extra_items,
            extra_assoc_items, pending_inner, lit_errs, pending_shape);
        recycle_vec(self.cfg_select_rest.get_mut());
        recycle_vec(self.cfg_select_ends.get_mut());
        macro_rules! maps { ($($f:ident => $probe:expr),*) => { $(recycle_map(&mut self.$f, &mut self.caps.$f, $probe);)* }; }
        maps!(frag_groups => 0, empty_vis => 0, frags => 0, meta_frags => "");
        recycle_set(&mut self.synth_parens, &mut self.caps.synth_parens);
    }

    /// The substitutions that start at `lo` (`TY_START` ..).
    #[inline]
    pub(super) fn frags_at(&self, lo: u32) -> u8 {
        if self.frags.is_empty() { 0 } else { self.frags.get(&lo).copied().unwrap_or(0) }
    }
}

// Drop only touches owned scratch. The parser's source and session can keep their original
// borrow lifetimes, and parse results can still move directly out of the parser.
struct ScratchLease(ParserBuffers);

impl Drop for ScratchLease {
    fn drop(&mut self) {
        return_scratch(&mut self.0, |row| &mut row.buffers, ParserBuffers::recycle);
    }
}

/// Names of the inline modules around the cursor.
pub struct ModuleStack(Vec<String>);

impl std::fmt::Debug for ModuleStack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { self.0.fmt(f) }
}

impl ModuleStack {
    pub fn push(&mut self, name: String) { self.0.push(name); }
}

impl std::ops::Deref for ModuleStack {
    type Target = Vec<String>;
    fn deref(&self) -> &Self::Target { &self.0 }
}

impl std::ops::DerefMut for ModuleStack {
    fn deref_mut(&mut self) -> &mut Self::Target { &mut self.0 }
}

impl<'a> IntoIterator for &'a ModuleStack {
    type Item = &'a String;
    type IntoIter = std::slice::Iter<'a, String>;
    fn into_iter(self) -> Self::IntoIter { self.0.iter() }
}

impl Drop for ModuleStack {
    fn drop(&mut self) {
        return_scratch(&mut self.0, |row| &mut row.modules, recycle_vec);
    }
}

#[derive(Default)]
struct InterpBuffer {
    map: HashMap<u32, ExprId>,
    kept_cap: usize,
}

struct Interpolations(InterpBuffer);

impl Interpolations {
    fn insert(&mut self, token: u32, expr: ExprId) { self.0.map.insert(token, expr); }
}

impl Drop for Interpolations {
    fn drop(&mut self) {
        return_scratch(&mut self.0, |row| &mut row.interp, |b| {
            recycle_map(&mut b.map, &mut b.kept_cap, ExprId(0));
        });
    }
}

pub struct Parser<'a> {
    scratch: ScratchLease,
    pub mod_stack: ModuleStack,
    interp: Interpolations,
    pub session: &'a std::sync::Arc<crate::Session>,
    pub src: &'a [u8],
    pub toks: lazy_bodies::Toks<'a>,
    pub pos: usize,
    pub edition: u16,
    pub ast: Ast,
    /// skip fn bodies (brace match over tokens); parse them on first compile
    pub lazy_bodies: bool,
    /// skip the fn bodies a later parse can do alone (body_outline): ParsedFile::part parses
    /// them on the first need
    pub lazy_auto: bool,
    /// parsing a file's skipped bodies (ParsedFile::part): macros resolve to built-ins only
    lazy_part: bool,
    /// parsing a hole body (sip LATE_HOLE): the literals it reads belong only to its crate's check
    hole_body: bool,
    /// expanding an item-position macro call: the late inputs it reads reach other crates only
    /// through the items it expands to
    item_macro: bool,
    /// inline `mod` stacks of skipped bodies inside inline modules: (body's first token, names)
    lazy_mods: Vec<(u32, Vec<String>)>,
    /// a skeleton lex's `T::LazyBody` flags (LexToks::lazy_meta; empty: computed when asked)
    lazy_meta: Vec<crate::lexer::LazyBodyTok>,
    /// a `T::LazyBody` this parse cannot keep: the file parses again from its full lex
    skeleton_fallback: bool,
    /// `macro_rules!` definitions visible to this file (None: no expansion, e.g. discovery)
    pub macros: Option<crate::macros::MacroScope>,
    /// this file's crate name (`$crate`)
    pub krate: String,
    /// text of macro expansions, addressed by positions >= src.len()
    pub ext: lazy_bodies::Seg<'a, u8>,
    /// expansion text ranges -> call-site position: (lo, hi, call lo)
    pub exp_map: OSeg<'a, Regions>,
    /// macro_rules expansion tokens substituted from a fragment -> the fragment token's own
    /// position (rustc: substituted tokens keep their spans), ascending by expansion position:
    /// (expansion position, origin position, length)
    pub tok_origin: OSeg<'a, Maps>,
    /// Complete token provenance, in spelling-buffer order (independent of Rust grammar).
    pub token_origins: OSeg<'a, Origins>,
    pub token_input: bool,
    pub sources: Option<std::sync::Arc<SourceRegistry>>,
    exp_depth: u32,
    /// inside the expansion of a built-in formatting macro (fmtmac), whose text may hold `super let`
    builtin_exp: u32,
    /// the file's written `#![recursion_limit]`, read on the first macro call
    rec_limit: std::cell::Cell<Option<Option<u32>>>,
    /// every `use` of the tokens so far, for `name_imported`'s quick answer
    import_summary: std::cell::RefCell<ImportSummary>,
    /// macro_rules expansions: (text lo, text hi, the macro's definition position in this
    /// file; 0 when defined elsewhere) -- the hygiene marks (ParsedFile::hyg_ctxt)
    pub rules_exp: OSeg<'a, Rules>,
    /// macro_rules body tokens -> their position in the definition: (expansion position,
    /// definition position, length), ascending
    pub body_origin: OSeg<'a, Maps>,
    /// fragments other than a `tt` a macro_rules transcription substituted (same file only) ->
    /// the position of their `$x` in the definition, where rustc reports a parse or match error
    /// on them: (expansion position, `$` position, length), ascending
    pub meta_origin: OSeg<'a, Maps>,
    /// proc-macro output tokens the macro made (spanned at its call site): (text lo, text hi,
    /// the macro crate's edition), ascending; every such range (edition_of reads the edition,
    /// ParsedFile::made_by_proc_macro that the macro made them)
    pub pm_editions: OSeg<'a, Regions>,
    /// file context for built-in macros (file!, module_path!, env!, cfg of derive inputs)
    pub bctx: Option<std::rc::Rc<crate::builtins::FileCtx>>,
    /// open inline modules with `#[no_implicit_prelude]`
    no_prelude: u32,
    /// the range pattern parsed last was written with `...`
    range_dots: bool,
    next_scope: u32,
    /// parsing the items of an impl / trait / extern block: generated items (anonymous consts)
    /// belong to the enclosing module, not to the impl
    in_assoc: u32,
    /// parsing the members of a trait (2015: parameters may be anonymous)
    in_trait: bool,
    /// a statement macro call is being resolved (`include!` there is an expression)
    stmt_ctx: bool,
    /// where the name of the last macro call stands that names an import of the crate out of the
    /// calling module's scope (rules_macro_inner; u32::MAX: none): rustc's "cannot find macro"
    macro_scope_miss: std::cell::Cell<u32>,
    /// the `include!` being expanded is an expression or statement: its file keeps a leading `#!`
    pub include_as_expr: bool,
    foreign_abi: Option<Option<Ident>>,
    /// inside a cfg'd-out item (parse_cfg_out): nothing is generated
    cfg_out: u32,
    /// the statement macro whose expansion is being parsed was called with a `;` after it: its
    /// last statement gets that `;` (rustc add_trailing_semicolon), so it is not a trailing macro
    expansion_semi: bool,
    /// the list element being parsed (`list_elem`, `mac_list_elem`): where it starts (u32::MAX:
    /// none), and which tokens end it (ELEM_LIST, ELEM_PAREN_FIRST, ELEM_MAC_ARG)
    list_elem_at: (u32, u8),
    /// the expression a macro call expands to is a list element by itself or a method call's
    /// receiver: its outer attributes are not gated (taken by the expansion's first `expr_bp`)
    expn_attrs_ungated: bool,
    /// the closure about to be parsed is marked #[rustc_inherit_overflow_checks] (closure_attrs; taken
    /// by `closure` when it starts, before any closure in its body)
    closure_inherit: bool,

}

// precedence levels
const P_ASSIGN: u8 = 1;
const P_RANGE: u8 = 2;
const P_OROR: u8 = 3;
const P_ANDAND: u8 = 4;
const P_CMP: u8 = 5;
const P_BOR: u8 = 6;
const P_BXOR: u8 = 7;
const P_BAND: u8 = 8;
const P_SHIFT: u8 = 9;
const P_ADD: u8 = 10;
const P_MUL: u8 = 11;
const P_AS: u8 = 12;

impl std::ops::Deref for Parser<'_> {
    type Target = ParserBuffers;
    fn deref(&self) -> &ParserBuffers { &self.scratch.0 }
}

impl std::ops::DerefMut for Parser<'_> {
    fn deref_mut(&mut self) -> &mut ParserBuffers { &mut self.scratch.0 }
}

impl<'a> Parser<'a> {
    pub fn new(sess: &'a std::sync::Arc<crate::Session>, src: &'a [u8], toks: impl Into<lazy_bodies::Toks<'a>>, edition: u16) -> Self {
        let (scratch, modules, interp) = crate::zone_alloc::kept_with(|| PARSER_SCRATCH.with(|stack| {
            let mut rows = stack.borrow_mut();
            let buffers = rows.iter_mut().rev().find_map(|r| r.buffers.take()).unwrap_or_else(ParserBuffers::new_kept);
            let modules = rows.iter_mut().rev().find_map(|r| r.modules.take()).unwrap_or_else(|| Vec::with_capacity(8));
            let interp = rows.iter_mut().rev().find_map(|r| r.interp.take()).unwrap_or_default();
            (buffers, modules, interp)
        }));
        Parser {
            scratch: ScratchLease(scratch),
            mod_stack: ModuleStack(modules),
            interp: Interpolations(interp),
            session: sess,
            src,
            toks: toks.into(),
            pos: 0,
            edition,
            ast: Ast::default(),
            lazy_bodies: false,
            lazy_auto: false,
            lazy_part: false,
            hole_body: false,
            item_macro: false,
            lazy_mods: Vec::new(),
            lazy_meta: Vec::new(),
            skeleton_fallback: false,
            macros: None,
            krate: String::new(),
            ext: Default::default(),
            exp_map: Default::default(),
            tok_origin: Default::default(),
            token_origins: Default::default(),
            token_input: false,
            sources: None,
            exp_depth: 0,
            builtin_exp: 0,
            rec_limit: std::cell::Cell::new(None),
            import_summary: Default::default(),
            rules_exp: Default::default(),
            body_origin: Default::default(),
            meta_origin: Default::default(),
            pm_editions: Default::default(),
            bctx: None,
            no_prelude: 0,
            range_dots: false,
            next_scope: 1,
            in_assoc: 0,
            in_trait: false,
            stmt_ctx: false,
            macro_scope_miss: std::cell::Cell::new(u32::MAX),
            include_as_expr: false,
            foreign_abi: None,
            cfg_out: 0,
            expansion_semi: false,
            list_elem_at: (u32::MAX, ELEM_LIST),
            expn_attrs_ungated: false,
            closure_inherit: false,
        }
    }

    // ------------------------------------------------------------ token helpers

    #[inline]
    fn kind(&self) -> T {
        self.toks.kind_at(self.pos)
    }
    #[inline]
    fn nth(&self, n: usize) -> T {
        let i = self.pos + n;
        if i < self.toks.len() {
            self.toks.kind_at(i)
        } else {
            T::Eof
        }
    }
    #[inline]
    fn tok(&self) -> Tok {
        self.toks.at(self.pos)
    }
    #[inline]
    fn lo(&self) -> u32 {
        self.toks.lo_at(self.pos)
    }
    #[inline]
    fn prev_hi(&self) -> u32 {
        if self.pos == 0 {
            0
        } else {
            self.toks.span_at(self.pos - 1).hi
        }
    }
    #[inline]
    fn bump(&mut self) -> Tok {
        let t = self.toks.at(self.pos);
        if t.kind != T::Eof {
            self.pos += 1;
        }
        t
    }
    #[inline]
    fn eat(&mut self, k: T) -> bool {
        if self.kind() == k {
            self.pos += 1;
            true
        } else {
            false
        }
    }
    #[cold]
    fn err<X>(&self, msg: &str) -> PResult<X> {
        let t = self.tok();
        let text = String::from_utf8_lossy(self.tok_text(t)).into_owned();
        Err(PErr {
            pos: t.lo,
            msg: format!("{} (found {:?} `{}`)", msg, t.kind, text),
        })
    }
    /// rustc_span `Ident::is_reserved` of a lifetime/label name (without its quote): the special
    /// identifiers (`_`), the keywords used always or reserved always, and the edition keywords
    /// (`async`/`await`/`dyn`/`try` from 2018, `gen` from 2024).
    pub(crate) fn reserved_name(name: &[u8], edition: u16) -> bool {
        match name {
            b"_" | b"as" | b"break" | b"const" | b"continue" | b"crate" | b"else" | b"enum" | b"extern" | b"false"
            | b"fn" | b"for" | b"if" | b"impl" | b"in" | b"let" | b"loop" | b"match" | b"mod" | b"move" | b"mut"
            | b"pub" | b"ref" | b"return" | b"self" | b"Self" | b"static" | b"struct" | b"super" | b"trait"
            | b"true" | b"type" | b"unsafe" | b"use" | b"where" | b"while" | b"abstract" | b"become" | b"box"
            | b"do" | b"final" | b"macro" | b"override" | b"priv" | b"typeof" | b"unsized" | b"virtual"
            | b"yield" => true,
            b"async" | b"await" | b"dyn" | b"try" => edition >= 2018,
            b"gen" => edition >= 2024,
            _ => false,
        }
    }
    /// A lifetime token in a lifetime position (rustc_parse `expect_lifetime`): a non-raw
    /// reserved name other than `'_` / `'static` is "lifetimes cannot use keyword names".
    fn lifetime_tok(&mut self) -> PResult<Ident> {
        let t = self.bump();
        let name = &self.tok_text(t)[1..];
        if !name.starts_with(b"r#") && !matches!(name, b"_" | b"static") && Self::reserved_name(name, self.edition) {
            return Err(PErr { pos: t.lo, msg: "lifetimes cannot use keyword names".to_string() });
        }
        Ok(Ident { lo: t.lo, hi: t.hi })
    }
    /// A label (rustc_parse `eat_label`): any non-raw reserved name, `'_` and `'static` included,
    /// is "labels cannot use keyword names".
    fn label_tok(&mut self) -> PResult<Ident> {
        let t = self.bump();
        let name = &self.tok_text(t)[1..];
        if !name.starts_with(b"r#") && Self::reserved_name(name, self.edition) {
            return Err(PErr { pos: t.lo, msg: "labels cannot use keyword names".to_string() });
        }
        Ok(Ident { lo: t.lo, hi: t.hi })
    }
    #[inline]
    fn expect(&mut self, k: T) -> PResult<Tok> {
        if self.kind() == k {
            if k == T::CloseBrace && self.doc_before() {
                return self.err("E0585: found a documentation comment that doesn't document anything");
            }
            Ok(self.bump())
        } else {
            self.err(&format!("expected {:?}", k))
        }
    }
    #[inline]
    fn text_of(&self, t: Tok) -> &[u8] {
        self.tok_text(t)
    }
    /// Text of a token: the file's source, or an expansion's text past its end.
    #[inline]
    pub fn tok_text(&self, t: Tok) -> &[u8] {
        self.bytes(t.lo, t.hi)
    }
    #[inline]
    pub fn bytes(&self, lo: u32, hi: u32) -> &[u8] {
        let base = self.src.len() as u32;
        if lo >= base {
            &self.ext[(lo - base) as usize..(hi - base) as usize]
        } else {
            &self.src[lo as usize..hi as usize]
        }
    }
    #[inline]
    fn is_word(&self, n: usize, w: &[u8]) -> bool {
        let i = self.pos + n;
        i < self.toks.len() && self.toks.kind_at(i) == T::Ident && self.text_of(self.toks.at(i)) == w
    }
    /// rustc_span symbol.rs: the reserved-for-future-use keywords are no identifiers (a raw
    /// identifier is); `_` names nothing but a pattern, a const or a rename.
    fn reserved_ident(&self, t: Tok) -> Option<String> {
        if t.kind != T::Ident {
            return None;
        }
        let text = self.tok_text(t);
        let reserved = match text {
            b"abstract" | b"become" | b"do" | b"final" | b"macro" | b"override" | b"priv" | b"typeof" | b"unsized" | b"virtual" => true,
            // (text a macro expanded keeps the edition of the macro's crate, which is not known here)
            b"gen" => self.edition >= 2024 && (t.lo as usize) < self.src.len(),
            _ => false,
        };
        if reserved {
            Some(format!("expected identifier, found reserved keyword `{}`", String::from_utf8_lossy(text)))
        } else {
            None
        }
    }

    fn ident_tok(&mut self) -> PResult<Ident> {
        if self.at_stmt_frag() { return self.stmt_frag_err("identifier"); }
        match self.kind() {
            T::Ident | T::RawIdent => {
                let t = self.tok();
                // `fn /// doc` ... a doc comment between an item keyword and its name
                if self.pos > 0 && matches!(self.toks.kind_at(self.pos - 1), T::KwFn | T::KwStruct | T::KwEnum | T::KwTrait | T::KwMod | T::KwType | T::KwStatic | T::KwConst) {
                    if let Some(pos) = self.doc_before_pos() {
                        return Err(PErr { pos, msg: "expected identifier, found doc comment".into() });
                    }
                }
                if let Some(m) = self.reserved_ident(t) {
                    return Err(PErr { pos: t.lo, msg: m });
                }
                if t.kind == T::Ident && self.tok_text(t) == b"_" {
                    return Err(PErr { pos: t.lo, msg: "expected identifier, found reserved identifier `_`".into() });
                }
                self.pos += 1;
                Ok(Ident { lo: t.lo, hi: t.hi })
            }
            // edition 2015: async/await/dyn/try are idents; they lex as idents there.
            _ => self.err("expected identifier"),
        }
    }
    /// Does an outer doc comment (`/// ..`, `/** .. */`) sit between the previous token and the
    /// current one? Such a comment documents the next item, field or statement; before a closing
    /// brace, a `;`, a `,` or the end of the file it documents nothing (E0584 / E0585).
    fn doc_before(&self) -> bool {
        self.doc_before_pos().is_some()
    }

    /// An inner doc comment (`//!`, `/*!`) between the previous token and the current one.
    fn inner_doc_before_pos(&self) -> Option<u32> {
        let cur = self.tok();
        let lo = cur.lo as usize;
        if lo > self.src.len() { return None; }
        let prev_hi = if self.pos == 0 { 0 } else { self.toks.at(self.pos - 1).hi as usize };
        if prev_hi > lo { return None; }
        let g = &self.src[prev_hi..lo];
        let mut i = 0;
        while i < g.len() {
            match g[i] {
                b' ' | b'\t' | b'\n' | b'\r' => i += 1,
                b'/' if g.get(i + 1) == Some(&b'/') => {
                    if g.get(i + 2) == Some(&b'!') { return Some((prev_hi + i) as u32); }
                    while i < g.len() && g[i] != b'\n' { i += 1; }
                }
                b'/' if g.get(i + 1) == Some(&b'*') => {
                    if g.get(i + 2) == Some(&b'!') { return Some((prev_hi + i) as u32); }
                    let mut depth = 0;
                    while i < g.len() {
                        if g[i] == b'/' && g.get(i + 1) == Some(&b'*') { depth += 1; i += 2; }
                        else if g[i] == b'*' && g.get(i + 1) == Some(&b'/') { depth -= 1; i += 2; if depth == 0 { break; } }
                        else { i += 1; }
                    }
                }
                _ => return None,
            }
        }
        None
    }

    /// The start of the doc comment `doc_before` found.
    fn doc_before_pos(&self) -> Option<u32> {
        let cur = self.tok();
        let lo = cur.lo as usize;
        if lo > self.src.len() {
            return None;
        }
        let prev_hi = if self.pos == 0 { 0 } else { self.toks.at(self.pos - 1).hi as usize };
        if prev_hi > lo {
            return None;
        }
        let g = &self.src[prev_hi..lo];
        let mut i = 0;
        while i < g.len() {
            match g[i] {
                b' ' | b'\t' | b'\n' | b'\r' => i += 1,
                b'/' if g.get(i + 1) == Some(&b'/') => {
                    if g.get(i + 2) == Some(&b'/') && g.get(i + 3) != Some(&b'/') {
                        return Some((prev_hi + i) as u32);
                    }
                    while i < g.len() && g[i] != b'\n' {
                        i += 1;
                    }
                }
                b'/' if g.get(i + 1) == Some(&b'*') => {
                    if g.get(i + 2) == Some(&b'*') && !matches!(g.get(i + 3), Some(b'*') | Some(b'/')) {
                        return Some((prev_hi + i) as u32);
                    }
                    let mut depth = 0;
                    while i < g.len() {
                        if g[i] == b'/' && g.get(i + 1) == Some(&b'*') {
                            depth += 1;
                            i += 2;
                        } else if g[i] == b'*' && g.get(i + 1) == Some(&b'/') {
                            depth -= 1;
                            i += 2;
                            if depth == 0 {
                                break;
                            }
                        } else {
                            i += 1;
                        }
                    }
                }
                _ => return None,
            }
        }
        None
    }

    fn is_ident(&self) -> bool {
        matches!(self.kind(), T::Ident | T::RawIdent)
    }

    // rustc_parse parser/mod.rs: Parser::break_and_eat; rustc_ast token.rs:
    // TokenKind::break_two_token_op. Speculative fragment parses restore every split.
    fn break_and_eat(&mut self, expected: T) -> bool {
        if self.eat(expected) { return true; }
        let rest = match (expected, self.kind()) {
            (T::Lt, T::Shl) => T::Lt,
            (T::Lt, T::Le) => T::Eq,
            (T::Lt, T::ShlEq) => T::Le,
            (T::Lt, T::LArrow) => T::Minus,
            (T::Gt, T::Shr) => T::Gt,
            (T::Gt, T::Ge) => T::Eq,
            (T::Gt, T::ShrEq) => T::Ge,
            (T::And, T::AndAnd) => T::And,
            (T::And, T::AndEq) => T::Eq,
            (T::Or, T::OrOr) => T::Or,
            (T::Or, T::OrEq) => T::Eq,
            (T::Plus, T::PlusEq) => T::Eq,
            _ => return false,
        };
        self.scratch.0.tok_undo.push((self.pos as u32, self.toks.at(self.pos)));
        self.toks.edit(self.pos, |t| { t.kind = rest; t.lo += 1; });
        true
    }
    fn eat_gt(&mut self) -> bool {
        self.break_and_eat(T::Gt)
    }
    fn expect_gt(&mut self) -> PResult<()> {
        if self.eat_gt() {
            Ok(())
        } else {
            self.err("expected `>`")
        }
    }
    fn eat_lt(&mut self) -> bool {
        self.break_and_eat(T::Lt)
    }
    fn eat_amp(&mut self) -> bool {
        self.break_and_eat(T::And)
    }
    fn eat_or(&mut self) -> bool {
        self.break_and_eat(T::Or)
    }

    // ------------------------------------------------------------ arenas

    fn mk_expr(&mut self, kind: ExprKind, lo: u32) -> ExprId {
        let hi = self.prev_hi();
        self.ast.push_expr(kind, lo, hi)
    }
    fn mk_pat(&mut self, p: Pat) -> PatId {
        self.ast.pats.push(p);
        PatId(self.ast.base_of(1) + self.ast.pats.len() as u32 - 1)
    }
    fn mk_ty(&mut self, t: Ty) -> TyId {
        self.ast.tys.push(t);
        TyId(self.ast.base_of(2) + self.ast.tys.len() as u32 - 1)
    }

    // ------------------------------------------------------------ token trees

    /// A fn body at `pos` (`{`) that a later parse can do alone (ParsedFile::part),
    /// holding no item (nothing a lazy parse adds to the
    /// item list: item keywords, item-level macros, array lengths that become constant items)
    /// and calling only built-in fn-like macros that this scope does not shadow with a
    /// `macro_rules!` (the lazy parse resolves macros by built-in name; it has no textual scope).
    /// Scans tokens only.
    /// Return the validated inner token range, or why it must stay eager. Reuse
    /// this outline to advance the declaration parser: do not scan a deferred
    /// body a second time just to find its closing brace.
    fn body_outline(&self) -> BodyOutline {
        let profile = self.session.runtime.profile;
        let _profile = crate::load_profile::span(profile, "parse-body-outline", self.bctx.as_ref().map_or("", |c| c.path.as_str()));
        if self.macros.is_none() {
            return BodyOutline::Eager(7);
        }
        // a body in macro output (derives): fine unless the lazy parse is off for it
        if self.toks.lo_at(self.pos) as usize >= self.src.len() && !self.session.options.lazy_macro_output {
            return BodyOutline::Eager(1);
        }
        let module = std::cell::OnceCell::new();
        let mut stack = vec![T::OpenBrace];
        let mut mismatched = None;
        // A file parse reads its kinds as one column (one byte per token); a part parse reads
        // them through its file's tokens.
        let kinds = self.toks.own_kinds_slice();
        let kind_at = |i: usize| match kinds { Some(k) => k[i], None => self.toks.kind_at(i) };
        let n = self.toks.len();
        // Most bodies come from no macro fragment: then no token needs its position looked up.
        let has_frags = !(self.frags.is_empty()
            && self.meta_frags.is_empty() && self.synth_parens.is_empty());
        let mut i = self.pos + 1;
        while i < n {
            let k = kind_at(i);
            if has_frags {
                // parse_part has no invisible type/path/statement boundaries (rustc_parse
                // interpolated nonterminals): consume these while their expansion's metadata is live.
                // Nor a one-token expression or literal fragment (meta_frags), which is one invisible
                // group as well (builtins.rs group_fragments).
                let lo = self.toks.lo_at(i);
                if self.frags_at(lo) & (TY_START | PATH_START | STMT_START) != 0
                    || self.meta_frags.contains_key(&lo) {
                    return BodyOutline::Eager(5);
                }
                // Nor the invisible parentheses of an expression fragment (synth_parens): there a false
                // `#[cfg]` at the fragment's start would leave `()` for the list element it removes
                // (list_elem), stringify! would print the parentheses, and a fragment written after
                // an expression would be its call arguments.
                if k == T::OpenParen && self.synth_parens.contains(&lo) {
                    return BodyOutline::Eager(5);
                }
            }
            match k {
                // a `fn(..)` type names no item (the skeleton lex defers its body too)
                T::KwFn if i + 1 < n && kind_at(i + 1) == T::OpenParen => {}
                T::OpenParen | T::OpenBracket | T::OpenBrace => stack.push(k),
                T::CloseParen | T::CloseBracket | T::CloseBrace => {
                    if !matches!((stack.pop(), k),
                        (Some(T::OpenParen), T::CloseParen) | (Some(T::OpenBracket), T::CloseBracket) | (Some(T::OpenBrace), T::CloseBrace)) {
                        mismatched.get_or_insert(self.toks.lo_at(i));
                    }
                    if stack.is_empty() {
                        // Eligibility is decided before reporting delimiter errors,
                        // just as when delim_tt scanned a second time after it.
                        return match mismatched {
                            Some(pos) => BodyOutline::Mismatched(pos),
                            // (a literal error in it is reported unless a cfg-stripped part of
                            // it holds it: that takes its parse)
                            None if self.lit_err_in(self.lo(), self.toks.lo_at(i)) => BodyOutline::Eager(8),
                            None => BodyOutline::Deferred(TokRange { lo: self.pos as u32 + 1, hi: i as u32 }),
                        };
                    }
                }
                T::KwPub | T::KwFn | T::KwImpl | T::KwStruct | T::KwEnum | T::KwTrait | T::KwMod | T::KwUse | T::KwStatic | T::KwExtern | T::KwType | T::Interp | T::Pound if k != T::Pound || (i + 1 < n && kind_at(i + 1) == T::Not) => return BodyOutline::Eager(if k == T::Interp { 5 } else { 2 }),
                T::KwConst if i + 2 < n && matches!(kind_at(i + 1), T::Ident | T::RawIdent) && kind_at(i + 2) == T::Colon => return BodyOutline::Eager(2),
                T::Ident if i + 1 < n && matches!(kind_at(i + 1), T::Ident | T::RawIdent) && { let s = self.toks.span_at(i); matches!(self.bytes(s.lo, s.hi), b"union" | b"macro") } => return BodyOutline::Eager(2),
                // a macro of the body's own: its calls need the definition, and its rules' text
                // (`$name:ident!()`) reads as calls of macros nothing defines
                T::Not if i > 0 && kind_at(i - 1) == T::Ident && { let s = self.toks.span_at(i - 1); self.bytes(s.lo, s.hi) == b"macro_rules" } => return BodyOutline::Eager(3),
                T::Not if i > 0 && matches!(kind_at(i - 1), T::Ident | T::RawIdent) && i + 1 < n && matches!(kind_at(i + 1), T::OpenParen | T::OpenBracket | T::OpenBrace) => {
                    let t = self.toks.at(i - 1);
                    let name = std::str::from_utf8(self.bytes(t.lo, t.hi)).unwrap_or("").trim_start_matches("r#");
                    // `std::x!` / `core::x!` / `alloc::x!` or a plain name
                    if i >= 2 && kind_at(i - 2) == T::PathSep {
                        let q = if i >= 3 { self.toks.at(i - 3) } else { return BodyOutline::Eager(6) };
                        let qn = self.bytes(q.lo, q.hi);
                        if !(matches!(qn, b"std" | b"core" | b"alloc") && (i < 4 || kind_at(i - 4) != T::PathSep)) {
                            return BodyOutline::Eager(6);
                        }
                    }
                    // the macros `#[no_implicit_prelude]` takes away are resolved by the eager parse
                    if self.no_prelude > 0 && self.edition >= 2018 && !(i >= 2 && kind_at(i - 2) == T::PathSep) && STD_PRELUDE_MACROS.contains(&name) {
                        return BodyOutline::Eager(6);
                    }
                    let m = self.macros.as_ref().unwrap();
                    let module = module.get_or_init(|| self.cur_module());
                    if m.lookup(name, &self.krate, &[], module).is_some() {
                        return BodyOutline::Eager(3);
                    }
                    let is_std_qual = i >= 2 && kind_at(i - 2) == T::PathSep;
                    let bdef = if is_std_qual || (STD_PRELUDE_MACROS.contains(&name) && !self.name_imported(name, i - 1)) {
                        crate::builtins::builtin_macro_def(name)
                    } else {
                        crate::builtins::macro_def_for(&self.krate, name)
                    };
                    match bdef {
                        // (`env!` / `option_env!` read late inputs: the load parses their bodies,
                        // as the skeleton lex keeps them, skip_body::PURE_EXPR_BUILTINS)
                        Some(d) if d.builtin < crate::builtins::HOSTED && !crate::builtins::is_item_level(d.builtin)
                            && !matches!(crate::builtins::from_id(d.builtin), crate::builtins::Builtin::Env | crate::builtins::Builtin::OptionEnv) => {}
                        // the parser's own built-ins (format family, assert*, vec!, matches!, ..:
                        // arguments parsed in place, MacArgs; Relax's dialect rule R2)
                        None if crate::program::BUILTIN_MACROS.contains(&name) && !matches!(name, "include" | "thread_local" | "global_asm" | "naked_asm" | "test" | "bench" | "test_case" | "derive" | "cfg_accessible" | "cfg_eval" | "global_allocator" | "alloc_error_handler" | "derive_const" | "compile_error") => {}
                        d => {
                            if lazy_stats_on() {
                                let k = format!("{}{}", name, match &d { None => " (unknown)", Some(d) if d.builtin >= crate::builtins::HOSTED => " (hosted)", _ => " (item-level)" });
                                *LAZY_MACROS.lock().unwrap().entry(k).or_insert(0) += 1;
                            }
                            return BodyOutline::Eager(6);
                        }
                    }
                }
                T::Eof => return BodyOutline::Eager(7),
                _ => {}
            }
            i += 1;
        }
        BodyOutline::Eager(7)
    }

    fn delim_tt(&mut self) -> PResult<(u8, TokRange)> {
        let open = self.kind();
        let d = match open {
            T::OpenParen => b'(',
            T::OpenBracket => b'[',
            T::OpenBrace => b'{',
            _ => return self.err("expected delimiter"),
        };
        self.pos += 1;
        let lo = self.pos as u32;
        // the open delimiters inside, innermost last: a closing one must match (rustc's lexer
        // builds token trees, `foo! { a )` is "mismatched closing delimiter")
        if let Some(kinds) = self.toks.own_kinds_slice() {
            return match delim_close(kinds, open, self.pos) {
                Ok(hi) => {
                    self.pos = hi + 1;
                    Ok((d, TokRange { lo, hi: hi as u32 }))
                }
                Err((at, msg)) => {
                    self.pos = at;
                    self.err(msg)
                }
            };
        }
        let mut open_inner: Vec<T> = Vec::new();
        loop {
            match self.kind() {
                k @ (T::OpenParen | T::OpenBracket | T::OpenBrace) => open_inner.push(k),
                k @ (T::CloseParen | T::CloseBracket | T::CloseBrace) => {
                    let inner = open_inner.pop();
                    let opener = inner.unwrap_or(open);
                    if !matches!((opener, k), (T::OpenParen, T::CloseParen) | (T::OpenBracket, T::CloseBracket) | (T::OpenBrace, T::CloseBrace)) {
                        return self.err("mismatched closing delimiter");
                    }
                    if inner.is_none() {
                        let hi = self.pos as u32;
                        self.pos += 1;
                        return Ok((d, TokRange { lo, hi }));
                    }
                }
                T::Eof => return self.err("unbalanced delimiters"),
                _ => {}
            }
            self.pos += 1;
        }
    }

    // ------------------------------------------------------------ built-in macro arguments

    fn mac_args(&mut self, path: &Path, toks: TokRange) -> u32 {
        let name = match self.ast.segs(path.segs).last() {
            Some(s) => self.seg_bytes(*s).to_vec(),
            None => return NO_MAC_ARGS,
        };
        if !args_in_place(&name) {
            return NO_MAC_ARGS;
        }
        // a qualified call is the built-in only where its path reaches it: `not_a_crate::vec!` is
        // rustc's E0433, never `vec!`
        if (path.segs.len() > 1 || path.global()) && !self.path_reaches_builtin(path) {
            return NO_MAC_ARGS;
        }
        let is_matches = matches!(name.as_slice(), b"matches" | b"assert_matches" | b"debug_assert_matches");
        let has_msg = name != b"matches" && is_matches;
        let is_vec = name == b"vec";
        let save = self.pos;
        self.pos = toks.lo as usize;
        let r = if matches!(name.as_slice(), b"asm" | b"global_asm" | b"naked_asm") { self.asm_args(toks.hi as usize) } else { self.mac_args_inner(is_matches, has_msg, is_vec, toks.hi as usize) };
        self.pos = save;
        match r {
            Ok(a) => {
                let base = self.ast.base_of(4);
                let args = &mut self.ast.cold_mut().mac_args;
                args.push(a);
                base + args.len() as u32 - 1
            }
            Err(_) => NO_MAC_ARGS,
        }
    }

    fn mac_args_inner(&mut self, is_matches: bool, has_msg: bool, is_vec: bool, hi: usize) -> PResult<MacArgs> {
        let mut a = MacArgs { exprs: List::EMPTY, repeat: false, pat: OptPatId::NONE, guard: OptExprId::NONE, asm: Opt::None };
        let mut exprs = Vec::new();
        if is_matches {
            exprs.push(self.expr()?);
            self.expect(T::Comma)?;
            a.pat = OptPatId::from(Some(self.pat_top()?));
            if self.eat(T::KwIf) {
                a.guard = OptExprId::from(Some(self.expr()?));
            }
            // `assert_matches!(e, pat if guard, "message {}", args)`: the format arguments follow
            if self.eat(T::Comma) && has_msg {
                while self.pos < hi {
                    exprs.push(self.expr()?);
                    if !self.eat(T::Comma) {
                        break;
                    }
                }
            }
        } else {
            while self.pos < hi {
                exprs.push(self.expr()?);
                if is_vec && exprs.len() == 1 && self.eat(T::Semi) {
                    exprs.push(self.expr()?);
                    a.repeat = true;
                    break;
                }
                if !self.eat(T::Comma) {
                    break;
                }
            }
        }
        if self.pos != hi {
            return self.err("unexpected tokens in macro arguments");
        }
        a.exprs = self.ast.push_list(exprs);
        Ok(a)
    }

    /// `asm!(templates.., operands.., options(..), clobber_abi(..))` (Reference
    /// inline-assembly.md [asm.syntax]); template strings become the leading `exprs`.
    fn asm_args(&mut self, hi: usize) -> PResult<MacArgs> {
        let mut a = MacArgs { exprs: List::EMPTY, repeat: false, pat: OptPatId::NONE, guard: OptExprId::NONE, asm: Opt::None };
        let mut spec = AsmArgs { templates: 0, ops: List::EMPTY, options: 0 };
        let mut exprs = Vec::new();
        let mut ops = Vec::new();
        // template strings: literals, or a macro call that makes one (`concat!(..)`)
        while self.pos < hi && (matches!(self.kind(), T::Str | T::RawStr) || (self.kind() == T::Ident && self.nth(1) == T::Not && !self.is_word(0, b"sym"))) {
            exprs.push(self.expr()?);
            spec.templates += 1;
            if !self.eat(T::Comma) {
                break;
            }
        }
        if spec.templates == 0 {
            return self.err("asm! needs a template string literal first");
        }
        while self.pos < hi {
            if self.is_word(0, b"options") && self.nth(1) == T::OpenParen {
                self.pos += 2;
                while self.kind() != T::CloseParen {
                    let t = self.bump();
                    let option = match self.text_of(t) {
                        b"noreturn" => ASM_NORETURN,
                        b"raw" => ASM_RAW,
                        b"att_syntax" => ASM_ATT_SYNTAX,
                        b"pure" => ASM_PURE,
                        b"nomem" => ASM_NOMEM,
                        b"readonly" => ASM_READONLY,
                        b"preserves_flags" => ASM_PRESERVES_FLAGS,
                        b"nostack" => ASM_NOSTACK,
                        b"may_unwind" => ASM_MAY_UNWIND,
                        b"," => continue,
                        _ => return self.err("unknown asm! option"),
                    };
                    // rustc_builtin_macros asm.rs validate_asm_args: an option given twice (in one
                    // `options(..)` or across several)
                    if spec.options & option != 0 {
                        let name = String::from_utf8_lossy(self.text_of(t)).into_owned();
                        return Err(PErr { pos: t.lo, msg: format!("the `{}` option was already provided", name) });
                    }
                    spec.options |= option;
                }
                self.expect(T::CloseParen)?;
            } else if self.is_word(0, b"clobber_abi") && self.nth(1) == T::OpenParen {
                self.pos += 2;
                while self.kind() != T::CloseParen && self.kind() != T::Eof {
                    let t = self.bump();
                    if matches!(t.kind, T::Str) {
                        let lit = self.text_of(t);
                        spec.options |= match lit {
                            b"\"C\"" | b"\"system\"" | b"\"efiapi\"" | b"\"C-unwind\"" | b"\"system-unwind\"" => ASM_CLOBBER_C,
                            b"\"sysv64\"" | b"\"sysv64-unwind\"" => ASM_CLOBBER_SYSV64,
                            b"\"win64\"" | b"\"win64-unwind\"" => ASM_CLOBBER_WIN64,
                            _ => ASM_CLOBBER_UNKNOWN,
                        };
                    }
                }
                self.expect(T::CloseParen)?;
            } else {
                let name = if matches!(self.kind(), T::Ident | T::RawIdent) && self.nth(1) == T::Eq {
                    let n = self.ident_tok()?;
                    self.pos += 1;
                    Some(n)
                } else {
                    None
                };
                let dir = match self.kind() {
                    T::KwIn => AsmDir::In,
                    T::KwConst => AsmDir::Const,
                    T::Ident => match self.text_of(self.tok()) {
                        b"out" => AsmDir::Out,
                        b"lateout" => AsmDir::LateOut,
                        b"inout" => AsmDir::InOut,
                        b"inlateout" => AsmDir::InLateOut,
                        b"sym" => AsmDir::Sym,
                        b"label" => AsmDir::Label,
                        _ => return self.err("expected an asm! operand"),
                    },
                    _ => return self.err("expected an asm! operand"),
                };
                self.pos += 1;
                let mut op = AsmOp { name: OptIdent::from(name), dir, reg: Ident { lo: 0, hi: 0 }, explicit: false, input: OptExprId::NONE, output: OptExprId::NONE };
                match dir {
                    AsmDir::Const | AsmDir::Sym => op.input = OptExprId::from(Some(self.expr()?)),
                    AsmDir::Label => {
                        if self.kind() != T::OpenBrace { return self.err("expected a block after `label`"); }
                        op.input = OptExprId::from(Some(self.expr()?));
                    }
                    _ => {
                        self.expect(T::OpenParen)?;
                        op.explicit = self.kind() == T::Str;
                        let t = self.bump();
                        op.reg = Ident { lo: t.lo, hi: t.hi };
                        self.expect(T::CloseParen)?;
                        let underscore = |p: &Self| p.is_word(0, b"_") && matches!(p.nth(1), T::Comma | T::CloseParen | T::Eof) ;
                        match dir {
                            AsmDir::In => op.input = OptExprId::from(Some(self.expr()?)),
                            AsmDir::Out | AsmDir::LateOut => {
                                if underscore(self) || (self.is_word(0, b"_") && self.pos + 1 >= hi) {
                                    self.pos += 1;
                                } else {
                                    op.output = OptExprId::from(Some(self.expr()?));
                                }
                            }
                            _ => {
                                let x = self.expr()?;
                                if self.eat(T::FatArrow) {
                                    op.input = OptExprId::from(Some(x));
                                    if self.is_word(0, b"_") && (self.pos + 1 >= hi || matches!(self.nth(1), T::Comma)) {
                                        self.pos += 1;
                                    } else {
                                        op.output = OptExprId::from(Some(self.expr()?));
                                    }
                                } else {
                                    op.input = OptExprId::from(Some(x));
                                    op.output = OptExprId::from(Some(x));
                                }
                            }
                        }
                    }
                }
                if let Some(x) = op.input.get() {
                    exprs.push(x);
                }
                if let Some(x) = op.output.get() {
                    if Some(x) != op.input.get() {
                        exprs.push(x);
                    }
                }
                ops.push(op);
            }
            if !self.eat(T::Comma) {
                break;
            }
        }
        if self.pos != hi {
            return self.err("unexpected tokens in asm! arguments");
        }
        a.exprs = self.ast.push_list(exprs);
        spec.ops = self.ast.push_list(ops);
        a.asm = Opt::Some(spec);
        Ok(a)
    }

    // ------------------------------------------------------------ attributes

    fn outer_attrs(&mut self) -> PResult<Vec<Attr>> {
        let mut v = Vec::new();
        while self.kind() == T::Pound && self.nth(1) == T::OpenBracket {
            self.pos += 1;
            let (_, toks) = self.delim_tt()?;
            self.unraw_attr(toks);
            self.meta_frags_in_attr(toks)?;
            self.attr_shape_now_or_later(toks)?;
            v.push(Attr { inner: false, toks });
        }
        Ok(self.expand_cfg_attrs(v))
    }

    /// After proc attributes have consumed the original paths, record builtin test
    /// attributes by their final token for the normal test harness stripping pass.
    fn normalize_builtin_test_attrs(&self, attrs: &mut [Attr]) {
        let Some(scope) = &self.macros else { return; };
        for a in attrs {
            let (lo, hi) = (a.toks.lo as usize, a.toks.hi as usize);
            if hi <= lo + 1 || hi > self.toks.len() { continue; }
            let mut path = Vec::new();
            for i in lo..hi {
                match self.toks.kind_at(i) {
                    T::Ident | T::RawIdent | T::KwCrate | T::KwSelfValue | T::KwSuper => path.push(String::from_utf8_lossy(self.tok_text(self.toks.at(i))).trim_start_matches("r#").to_string()),
                    T::PathSep => { if i == lo { path.push(String::new()); } }
                    _ => { path.clear(); break; }
                }
            }
            if scope.builtin_test_path(&self.krate, &self.cur_module(), &path) { a.toks.lo = a.toks.hi - 1; }
        }
    }

    fn test_fn_active(&self, attrs: &[Attr]) -> bool {
        let Some(ctx) = &self.bctx else { return true; };
        if ctx.cfg.set.iter().any(|s| s == "test") { return true; }
        let view = lazy_bodies::TokView::new(self.src, &self.toks, &self.ext);
        !crate::cfg::is_test(view.src(), attrs)
    }

    /// The shape of `cfg`, `cfg_attr` and `derive` attributes (rustc_attr_parsing cfg.rs
    /// `parse_cfg_entry`, `parse_cfg_attr`): a cfg predicate is `name`, `name = "str"`,
    /// `all(..)`, `any(..)`, `not(..)` or a boolean.
    /// `cfg` / `cfg_attr` are read (and so checked) while the configuration is evaluated; the other
    /// attributes only once their item is known to be configured in. Inside code that is already
    /// configured out nothing is evaluated, so nothing is checked: rustc's StripUnconfigured never
    /// visits a stripped node's attributes (`#[cfg(any())] { #[cfg(version("1.76"))] .. }`), and
    /// rustc expands nothing there (`#[link_section = concat!(dep::name!(..))]`, whose call only
    /// configured-in code resolves).
    fn attr_shape_now_or_later(&mut self, toks: TokRange) -> PResult<()> {
        if self.cfg_out > 0 { return Ok(()); }
        let first = if (toks.lo as usize) < self.toks.len() { self.tok_text(self.toks.at(toks.lo as usize)) } else { b"" };
        if first == b"cfg" || first == b"cfg_attr" {
            return self.check_attr_shape(toks);
        }
        self.pending_shape.push((toks, None));
        Ok(())
    }

    /// rustc_expand expand.rs: fully_expand_fragment visits attribute value expressions;
    /// rustc_attr_parsing parser.rs: expr_to_lit checks the expanded value.
    fn attr_value_macro(&mut self, toks: TokRange) -> PResult<()> {
        let (lo, hi) = (toks.lo as usize, toks.hi as usize);
        if hi <= lo + 3 || hi > self.toks.len() { return Ok(()); }
        // the attribute's path, then `=`, then its expression
        let mut i = lo;
        while i < hi && matches!(self.toks.kind_at(i), T::Ident | T::RawIdent | T::PathSep) { i += 1; }
        if i == lo || i + 3 >= hi || self.toks.kind_at(i) != T::Eq { return Ok(()); }
        let (save, err_pos) = (self.pos, self.toks.lo_at(i + 1));
        self.pos = i + 1;
        let call = self.mac_ahead();
        if !call { self.pos = save; return Ok(()); }
        let path = self.path(true);
        self.pos = save;
        let path = path?;
        // rustc_expand module.rs: mod_file_path_from_attr rejects macros before loading modules.
        if i == lo + 1 && self.tok_text(self.toks.at(lo)) == b"path" {
            return Ok(());
        }
        let seg = self.ast.segs(path.segs).last().unwrap();
        let name = String::from_utf8_lossy(self.seg_bytes(*seg)).into_owned();
        if name == "compile_error" && i + 4 < hi && self.toks.kind_at(i + 4) == T::Str {
            let msg = crate::lit::unescape_str(&String::from_utf8_lossy(self.tok_text(self.toks.at(i + 4))));
            return Err(PErr { pos: err_pos, msg });
        }
        if self.macros.is_none() || self.lazy_part {
            if crate::builtins::builtin_macro_def(&name).is_none() { return Ok(()); }
        } else if self.rules_macro(&path).is_none() {
            if self.name_imported(&name, self.pos) || crate::program::BUILTIN_MACROS.contains(&name.as_str()) || fmtmac::is_builtin(name.as_bytes()) { return Ok(()); }
            return Err(PErr { pos: err_pos, msg: format!("cannot find macro `{name}` in this scope") });
        }
        let value = self.eager_macro_arg(TokRange { lo: (i + 1) as u32, hi: hi as u32 })?;
        crate::builtins::eval_lit_range(self, value.lo as usize, value.hi as usize).map_err(|msg| PErr { pos: err_pos, msg })?;
        Ok(())
    }

    /// An `$e:expr` / `$l:literal` fragment where an attribute wants an identifier (its path, a `cfg_attr`
    /// attribute) or a literal / meta item (a list entry): rustc's interpolated expression is a metavariable.
    fn meta_frags_in_attr(&self, toks: TokRange) -> PResult<()> {
        if self.meta_frags.is_empty() { return Ok(()); }
        let (lo, hi) = (toks.lo as usize, toks.hi as usize);
        if hi <= lo || hi > self.toks.len() { return Ok(()); }
        if self.meta_frags.contains_key(&{ self.toks.lo_at(lo) }) {
            return Err(PErr { pos: self.toks.lo_at(lo), msg: "expected identifier, found metavariable".into() });
        }
        let mut depth = 0i32;
        for i in lo + 1..hi {
            match self.toks.kind_at(i) {
                T::OpenParen | T::OpenBracket | T::OpenBrace => depth += 1,
                T::CloseParen | T::CloseBracket | T::CloseBrace => depth -= 1,
                _ => {}
            }
            if depth == 1 && matches!(self.toks.kind_at(i), T::OpenParen | T::Comma) && i + 1 < hi {
                let t = self.toks.at(i + 1);
                // (a fragment that is a literal stays a literal)
                if let Some(&kind) = self.meta_frags.get(&{ t.lo }) {
                    if kind == "expr" && !matches!(t.kind, T::Int | T::Float | T::Str | T::ByteStr | T::CStr | T::RawStr | T::Char | T::Byte | T::KwTrue | T::KwFalse | T::Minus) {
                        return Err(PErr { pos: t.lo, msg: "expected a literal (`1u8`, `1.0f32`, `\"string\"`, etc.) here, found `expr` metavariable".into() });
                    }
                }
            }
        }
        Ok(())
    }

    fn check_pending_attrs(&mut self) -> PResult<()> {
        let pending = std::mem::take(&mut self.pending_shape);
        for (toks, err) in pending {
            if let Some(e) = err {
                return Err(e);
            }
            self.attr_value_macro(toks)?;
            self.check_attr_shape(toks)?;
        }
        Ok(())
    }

    fn check_attr_shape(&mut self, toks: TokRange) -> PResult<()> {
        let (lo, hi) = (toks.lo as usize, toks.hi as usize);
        if hi <= lo || hi > self.toks.len() || self.toks.kind_at(lo) != T::Ident {
            return Ok(());
        }
        // an attribute's path takes no generic arguments (`#[$p]` with `$p:path` = `inline<u8>`)
        {
            let mut i = lo + 1;
            while i + 1 < hi && self.toks.kind_at(i) == T::PathSep && self.toks.kind_at(i + 1) == T::Ident { i += 2; }
            if i < hi && self.toks.kind_at(i) == T::Lt {
                return Err(PErr { pos: self.toks.lo_at(i), msg: "unexpected generic arguments in path".into() });
            }
        }
        let name = self.tok_text(self.toks.at(lo));
        let which = match name {
            b"cfg" => 0,
            b"cfg_attr" => 1,
            b"derive" => 2,
            _ => return Ok(()),
        };
        let bad = |this: &Self, at: usize, what: &str| -> PResult<()> {
            Err(PErr { pos: this.toks.lo_at(at.min(hi - 1)), msg: format!("E0539: malformed `{}` attribute input -- {}", String::from_utf8_lossy(this.tok_text(this.toks.at(lo))), what) })
        };
        let kind = |i: usize| if i < hi { self.toks.kind_at(i) } else { T::Eof };
        if kind(lo + 1) != T::OpenParen {
            return bad(self, lo, "expected this to be a list");
        }
        let close = hi - 1;
        if self.toks.kind_at(close) != T::CloseParen {
            return Ok(());
        }
        if which == 2 {
            return Ok(());
        }
        let mut i = lo + 2;
        if i >= close {
            return bad(self, lo, "expected an argument here");
        }
        self.cfg_entry(&mut i, close).or_else(|m| bad(self, i, &m))?;
        if which == 0 {
            if i < close && !(kind(i) == T::Comma && i + 1 == close) {
                return bad(self, i, "expected a single argument here");
            }
            return Ok(());
        }
        // cfg_attr: `pred , attr (, attr)* ,?`
        if kind(i) != T::Comma {
            return Err(PErr { pos: self.toks.lo_at(i.min(hi - 1)), msg: "expected `,`, found end of `cfg_attr`".into() });
        }
        i += 1;
        while i < close {
            // an attribute: an identifier path (or `unsafe(..)`), then its arguments
            if !matches!(kind(i), T::Ident | T::RawIdent | T::KwUnsafe | T::PathSep) {
                return Err(PErr { pos: self.toks.lo_at(i), msg: "expected identifier".into() });
            }
            let mut depth = 0;
            while i < close {
                match kind(i) {
                    T::OpenParen | T::OpenBracket | T::OpenBrace => depth += 1,
                    T::CloseParen | T::CloseBracket | T::CloseBrace => depth -= 1,
                    T::Comma if depth == 0 => break,
                    _ => {}
                }
                i += 1;
            }
            if kind(i) == T::Comma {
                i += 1;
            }
        }
        Ok(())
    }

    /// One cfg predicate at `*i` (bounded by `end`); Err is the note.
    fn cfg_entry(&self, i: &mut usize, end: usize) -> Result<(), String> {
        let k = if *i < end { self.toks.kind_at(*i) } else { T::Eof };
        match k {
            // an `$e:expr` fragment is substituted in parentheses (an interpolated expression is one
            // meta item to rustc); such a paren pair only exists in macro expansion text
            T::OpenParen if (self.toks.lo_at(*i) as usize) >= self.src.len() => {
                *i += 1;
                self.cfg_entry(i, end)?;
                if *i < end && self.toks.kind_at(*i) == T::CloseParen {
                    *i += 1;
                    Ok(())
                } else {
                    Err("expected `)`".into())
                }
            }
            T::KwTrue | T::KwFalse => {
                *i += 1;
                Ok(())
            }
            T::Ident | T::RawIdent => {
                let name = self.tok_text(self.toks.at(*i)).to_vec();
                *i += 1;
                let next = if *i < end { self.toks.kind_at(*i) } else { T::Eof };
                match next {
                    T::PathSep => Err("expected a valid identifier here".into()),
                    T::Eq => {
                        *i += 1;
                        if *i < end && matches!(self.toks.kind_at(*i), T::Str | T::RawStr) {
                            *i += 1;
                            Ok(())
                        } else {
                            Err("expected a string literal here".into())
                        }
                    }
                    T::OpenParen if matches!(name.as_slice(), b"all" | b"any" | b"not") => {
                        *i += 1;
                        let mut n = 0;
                        while *i < end && self.toks.kind_at(*i) != T::CloseParen {
                            self.cfg_entry(i, end)?;
                            n += 1;
                            if *i < end && self.toks.kind_at(*i) == T::Comma {
                                *i += 1;
                            } else {
                                break;
                            }
                        }
                        if *i >= end || self.toks.kind_at(*i) != T::CloseParen {
                            return Err("expected `)`".into());
                        }
                        *i += 1;
                        if name.as_slice() == b"not" && n != 1 {
                            return Err("expected a single argument here".into());
                        }
                        Ok(())
                    }
                    T::OpenParen => Err("invalid predicate".into()),
                    _ => Ok(()),
                }
            }
            _ => Err("expected a valid identifier here".into()),
        }
    }

    /// Raw identifiers in an attribute are its plain names (`#[r#repr(r#C, r#packed)]` is
    /// `#[repr(C, packed)]`): every reader compares attribute names by text.
    fn unraw_attr(&mut self, toks: TokRange) {
        for i in toks.lo as usize..(toks.hi as usize).min(self.toks.len()) {
            if self.toks.kind_at(i) == T::RawIdent && self.tok_text(self.toks.at(i)).starts_with(b"r#") {
                self.toks.edit(i, |t| { t.kind = T::Ident; t.lo += 2; });
            }
        }
    }
    fn inner_attrs(&mut self, v: &mut Vec<Attr>) -> PResult<()> {
        let mut new = Vec::new();
        while self.kind() == T::Pound && self.nth(1) == T::Not && self.nth(2) == T::OpenBracket {
            self.pos += 2;
            let (_, toks) = self.delim_tt()?;
            self.unraw_attr(toks);
            self.meta_frags_in_attr(toks)?;
            self.attr_shape_now_or_later(toks)?;
            new.push(Attr { inner: true, toks });
        }
        v.extend(self.expand_cfg_attrs(new));
        Ok(())
    }

    /// `#[cfg_attr(pred, a, b)]` -> `#[a] #[b]` or nothing, as the attributes are parsed (rustc
    /// expands cfg_attr before anything reads attributes: rustc_expand config.rs), so derives,
    /// `path`, `link_name`, `repr` .. never see a cfg_attr. Needs the crate's cfg (file context).
    fn expand_cfg_attrs(&self, v: Vec<Attr>) -> Vec<Attr> {
        let ctx = match &self.bctx {
            Some(c) => c.clone(),
            None => return v,
        };
        let view = lazy_bodies::TokView::new(self.src, &self.toks, &self.ext);
        let p = view.src();
        if !v.iter().any(|a| a.toks.hi > a.toks.lo && crate::cfg::tok_str(p, a.toks.lo as usize) == b"cfg_attr") {
            return v;
        }
        if crate::macros::uses::recording() {
            // `#[cfg_attr(pred,)]`: one top-level comma, the last token (unused_attributes)
            for a in &v {
                if a.toks.hi <= a.toks.lo || crate::cfg::tok_str(p, a.toks.lo as usize) != b"cfg_attr" { continue; }
                let (mut depth, mut commas, mut last_comma) = (0i32, 0u32, false);
                let (lo, hi) = (a.toks.lo as usize, a.toks.hi as usize);
                for i in lo + 1..hi {
                    let k = self.toks.kind_at(i);
                    match k {
                        T::OpenParen | T::OpenBracket | T::OpenBrace => depth += 1,
                        T::CloseParen | T::CloseBracket | T::CloseBrace => depth -= 1,
                        T::Comma if depth == 1 => commas += 1,
                        _ => {}
                    }
                    if k == T::Comma && depth == 1 && i + 2 == hi { last_comma = true; }
                }
                if commas == 1 && last_comma {
                    let file = self.bctx.as_ref().map_or("", |c| c.path.as_str()).to_string();
                    crate::macros::uses::cfg_attr_empty(&file, self.toks.lo_at(lo));
                }
            }
        }
        crate::cfg::expand_cfg_attr_list(p, &v, &ctx.cfg)
    }

    // ------------------------------------------------------------ file

    pub fn parse_file(&mut self) -> PResult<()> {
        let mut attrs = Vec::new();
        self.inner_attrs(&mut attrs)?;
        // a module file whose inner #![cfg] is false is removed with its module (rustc
        // config.rs): nothing in it is parsed or expanded
        if !self.cfg_active(&attrs) {
            self.ast.root_attrs = attrs.into();
            self.lit_errs.clear();
            return Ok(());
        }
        self.ast.root_attrs = attrs.into();
        let items = self.items_until(T::Eof)?;
        self.ast.root_items = items.into();
        self.check_pending_attrs()?;
        Ok(())
    }

    // ------------------------------------------------------------ macro_rules!

    /// Registers a `macro_rules! name { .. }` definition (tokens in `toks`).
    fn define_rules(&mut self, definition: u32, name: Ident, toks: TokRange, exported: bool, local_inner: bool) -> PResult<()> {
        if self.macros.is_none() {
            return Ok(());
        }
        self.macro_rules_syntax(toks)?;
        // a raw identifier names the same macro (`macro_rules! r#try` is `try!`)
        let n = String::from_utf8_lossy(self.bytes(name.lo, name.hi)).trim_start_matches("r#").to_string();
        let mt = crate::macros::mtoks(self, &self.toks.range(toks.lo as usize, toks.hi as usize));
        let file = self.bctx.as_ref().map_or("", |c| c.path.as_str());
        // a macro_rules! written by an expansion has the edition of the tokens that wrote it
        let edition = self.edition_at(definition);
        let rule_scope = self.scope_stack.last().copied().unwrap_or(0);
        self.scratch.0.rule_scopes.push((name.lo, rule_scope));
        // Expansion offsets are synthetic, but an item still belongs to its invocation's
        // module. Losing that owner exposes generated macros to unrelated sibling modules.
        let def_mod = self.cur_module();
        let mut invocation = name.lo;
        while invocation as usize >= self.src.len() {
            let Some(call) = region_of(self.exp_map.view(), invocation).filter(|&call| call < invocation) else { break; };
            invocation = call;
        }
        let scope_pos = (invocation != name.lo).then_some(invocation);
        // (the macro is still this crate's: only its `$crate` is the other's, named here as a
        // transcription names it)
        let mt = match self.dollar_crate_of(name.lo) {
            Some(krate) => crate::macros::name_dollar_crate(mt, krate),
            None => mt,
        };
        let scope = self.macros.as_mut().unwrap();
        scope.define_tokens(&n, &self.krate, edition, file, &def_mod, name.lo, scope_pos, exported, local_inner, &mt)
            .map_err(|msg| PErr { pos: name.lo, msg })?;
        if let Some(d) = scope.local.last() {
            crate::macros::check_rules(d, edition).map_err(|msg| PErr { pos: name.lo, msg })?;
        }
        Ok(())
    }

    /// The crate `$crate` names in a `macro_rules!` that a proc macro wrote at `pos`, when it is
    /// not this one. A proc macro's tokens are spanned at its call (rustc: `Span::call_site()`),
    /// so a `$crate` it writes has the call's hygiene: called inside the expansion of another
    /// crate's `macro_rules!`, it names that crate. proc-macro-hack rests on this: its exported
    /// `macro_rules!` derives on an enum, the derive writes `macro_rules! proc_macro_call` with
    /// the macro's output, and that output says `$crate::..` for the crate that exports the macro
    /// (`unic_langid::langid!`: `$crate::subtags::Language`). A `macro_rules!` that a
    /// `macro_rules!` expansion wrote itself has no `$crate` left to name (transcription named
    /// it), or has the caller's own tokens: this crate's. (A lazily parsed body runs built-in
    /// macros only, and its parse sees no `foreign_rules` of the load: no proc macro writes a
    /// definition there.)
    fn dollar_crate_of(&self, mut pos: u32) -> Option<&str> {
        let src = self.src.len() as u32;
        let mut called = false;
        for _ in 0..64 {
            if pos < src {
                return None;
            }
            if self.rules_exp.floor(pos).is_some_and(|(_, r)| pos < r.1) {
                if !called {
                    return None;
                }
                let i = self.foreign_rules.partition_point(|r| r.0 <= pos);
                return self.foreign_rules[..i].last().filter(|r| pos < r.1).map(|r| r.2.as_str());
            }
            // a proc macro's (or a built-in's) output: on to where it was called
            pos = region_of(self.exp_map.view(), pos).filter(|&call| call < pos)?;
            called = true;
        }
        None
    }

    /// rustc_expand `compile_declarative_macro`: the rules are `(matcher) => {body}` separated by
    /// `;`, and a `$` is followed by an identifier, `(` or `{` (mbe `parse_tree`).
    fn macro_rules_syntax(&self, toks: TokRange) -> PResult<()> {
        let (lo, end) = (toks.lo as usize, toks.hi as usize);
        let kind = |i: usize| if i < end { self.toks.kind_at(i) } else { T::Eof };
        let is_open = |k: T| matches!(k, T::OpenParen | T::OpenBracket | T::OpenBrace);
        let desc = |this: &Self, i: usize| String::from_utf8_lossy(this.tok_text(this.toks.at(i))).into_owned();
        for i in lo..end {
            if kind(i) == T::Dollar && kind(i + 1) == T::OpenBracket {
                return Err(PErr { pos: self.toks.lo_at(i + 1), msg: "expected `(` or `{`, found `[`".into() });
            }
        }
        let mut i = lo;
        while i < end {
            if !is_open(kind(i)) { return Err(PErr { pos: self.toks.lo_at(i), msg: format!("expected one of: `(`, `[`, or `{{`, found `{}`", desc(self, i)) }); }
            let Some(c) = self.tok_close_of(i, end) else { return Ok(()) };
            i = c + 1;
            if kind(i) != T::FatArrow {
                if i >= end { return Err(PErr { pos: self.toks.lo_at(c), msg: "expected `=>`".into() }); }
                return Err(PErr { pos: self.toks.lo_at(i), msg: format!("expected `=>`, found `{}`", desc(self, i)) });
            }
            i += 1;
            if !is_open(kind(i)) {
                if i >= end { return Err(PErr { pos: self.toks.lo_at(i - 1), msg: "expected macro body".into() }); }
                return Err(PErr { pos: self.toks.lo_at(i), msg: "macro rhs must be delimited".into() });
            }
            let Some(c) = self.tok_close_of(i, end) else { return Ok(()) };
            i = c + 1;
            if i < end {
                if kind(i) != T::Semi { return Err(PErr { pos: self.toks.lo_at(i), msg: format!("expected `;`, found `{}`", desc(self, i)) }); }
                i += 1;
            }
        }
        Ok(())
    }

    /// Whether the prescan read this file: its module is in its crate's tree (CrateMods::mods),
    /// which holds the file's `use` items. A module a macro declares (`decl!(leaf)` expanding to
    /// `mod leaf;`) is not, and its file's imports reach a macro lookup only as this parse
    /// records them (relax issue 183: `use crate::macros::h3;` in such a file, then `h3!()`: "macro
    /// `h3!` is not supported"). A crate the prescan has no tree of is taken as read.
    fn file_prescanned(&self) -> bool {
        let (Some(m), Some(c)) = (self.macros.as_ref(), self.bctx.as_ref()) else { return true };
        m.table.crates.get(&self.krate).is_none_or(|t| t.mods.contains(&c.module_path))
    }

    pub(super) fn use_vis(&self, vis: Vis) -> crate::macros::UseVis {
        use crate::macros::UseVis;
        if self.scope_stack.len() > self.mod_stack.len() || self.lazy_part {
            return UseVis::Private;
        }
        match vis.kind() {
            VisKind::Private | VisKind::SelfMod => UseVis::Private,
            VisKind::Pub => UseVis::Pub,
            VisKind::Crate => UseVis::Crate,
            VisKind::Super => UseVis::Super,
            VisKind::In(row) => {
                let path = self.ast.row(row);
                let mut segs = Vec::new();
                if path.global() { segs.push(String::new()); }
                for sg in self.ast.segs(path.segs) { segs.push(self.seg_text(sg)); }
                if segs.len() >= 2 && segs[0].is_empty() && segs[1].starts_with("__relax_crate_") {
                    segs.remove(0);
                }
                if segs.first().and_then(|s| s.strip_prefix("__relax_crate_")) == Some(self.krate.as_str()) {
                    segs[0] = "crate".to_string();
                }
                match segs.as_slice() {
                    [s] if s == "crate" => UseVis::Crate,
                    [s] if s == "self" => UseVis::Private,
                    [s] if s == "super" => UseVis::Super,
                    _ => UseVis::In(segs),
                }
            }
        }
    }

    /// A `use` item's bindings for macro lookups in this parse (MacroScope::add_use).
    fn record_use(&self, global: bool, tree: &UseTree, vis: crate::macros::UseVis) {
        let Some(m) = self.macros.as_ref() else { return };
        let module = self.cur_module();
        let mut prefix: Vec<String> = Vec::new();
        if global {
            prefix.push(String::new());
        }
        self.record_use_tree(m, &module, &mut prefix, tree, &vis);
    }

    /// Whether the qualified macro path `path` reaches a built-in (MacroScope::reaches_builtin); with
    /// no macro table, as the name says.
    fn path_reaches_builtin(&self, path: &Path) -> bool {
        let Some(m) = self.macros.as_ref() else { return true };
        let mut full: Vec<String> = Vec::new();
        if path.global() { full.push(String::new()); }
        full.extend(self.ast.segs(path.segs).iter().map(|s| self.seg_text(s)));
        // `::__relax_crate_x::m!` is `$crate::m!` of crate x
        if full.len() >= 2 && full[0].is_empty() && full[1].starts_with("__relax_crate_") {
            full.remove(0);
        }
        m.reaches_builtin(&self.krate, &self.cur_module(), &full)
    }

    pub(super) fn seg_bytes(&self, seg: PathSeg) -> &[u8] {
        let name = self.ast.seg_name(seg);
        self.bytes(name.lo, name.hi)
    }

    fn seg_text(&self, sg: &PathSeg) -> String {
        match self.ast.seg_kind(*sg) {
            SegKind::Crate => "crate".to_string(),
            SegKind::Super => "super".to_string(),
            SegKind::SelfValue => "self".to_string(),
            _ => String::from_utf8_lossy(self.seg_bytes(*sg)).trim_start_matches("r#").to_string(),
        }
    }

    fn record_use_tree(&self, m: &crate::macros::MacroScope, module: &str, prefix: &mut Vec<String>, tree: &UseTree, vis: &crate::macros::UseVis) {
        match tree {
            UseTree::Path(sg, rest) => {
                let s = self.seg_text(sg);
                if prefix.len() == 1 && prefix[0].is_empty() && s.starts_with("__relax_crate_") {
                    prefix[0] = s;
                    self.record_use_tree(m, module, prefix, self.ast.use_tree(*rest), vis);
                    prefix[0] = String::new();
                } else {
                    prefix.push(s);
                    self.record_use_tree(m, module, prefix, self.ast.use_tree(*rest), vis);
                    prefix.pop();
                }
            }
            UseTree::Name(sg, rename) => {
                let name = self.seg_text(sg);
                let bind = match rename.get() {
                    Some(r) => String::from_utf8_lossy(self.bytes(r.lo, r.hi)).trim_start_matches("r#").to_string(),
                    None => name.clone(),
                };
                if bind == "_" || name == "self" {
                    return;
                }
                let mut p = prefix.clone();
                p.push(name);
                m.add_use(module, bind, p, vis.clone());
            }
            UseTree::Glob => m.add_glob_use(module, prefix.clone(), vis.clone()),
            UseTree::Group(v) => {
                for t in self.ast.list(*v) {
                    self.record_use_tree(m, module, prefix, t, vis);
                }
            }
        }
    }

    /// The module the parser is in (`module_path!` form: the file's module and inline `mod`s).
    /// Whether a macro path's module part names the crate root from the current module.
    fn names_crate_root(&self, mpath: &[String]) -> bool {
        let module = self.cur_module();
        let mut depth = module.split("::").count() - 1;
        for s in mpath {
            match s.as_str() {
                "" | "crate" => depth = 0,
                "self" => {}
                "super" => depth = depth.saturating_sub(1),
                s if s.strip_prefix("__relax_crate_") == Some(self.krate.as_str()) => depth = 0,
                _ => return false,
            }
        }
        depth == 0
    }

    pub fn cur_module(&self) -> String {
        let mut m = match &self.bctx {
            Some(c) => c.module_path.clone(),
            None => self.krate.clone(),
        };
        for s in &self.mod_stack {
            m.push_str("::");
            m.push_str(s);
        }
        m
    }

    /// Is `name` bound by an import in an enclosing item scope?
    fn name_imported(&self, name: &str, at: usize) -> bool {
        let module = self.cur_module();
        if !self.may_import(name, &module, crate::macro_reg::Kind::Bang) { return false; }
        let Some(scopes) = crate::builtins::scoped_imports(self, at) else { return false };
        scopes.iter().any(|uses| uses.iter().any(|u| u.bind.as_deref() == Some(name))
            || self.macros.as_ref().is_some_and(|m| m.proc_macro_import(&self.krate, &module, uses, name, crate::macro_reg::Kind::Bang).is_some()))
    }

    /// Can any `use` of this parser's tokens (the file and its expansions so far, active or
    /// not) bind `name`, by name or through a glob that names a proc macro `name` of `kind`?
    /// The imports in scope anywhere are a subset of these, so `false` is exact and spares the
    /// scope walk (`builtins::scoped_imports`) of every macro call and attribute.
    pub(crate) fn may_import(&self, name: &str, module: &str, kind: crate::macro_reg::Kind) -> bool {
        let mut summary = self.import_summary.borrow_mut();
        let s = &mut *summary;
        let n = self.toks.len();
        if s.scanned < n {
            let mut uses = Vec::new();
            let mut i = s.scanned;
            while i < n {
                if self.toks.kind_at(i) == T::KwUse {
                    if let Some(stop) = (i + 1..n).find(|&j| self.toks.kind_at(j) == T::Semi) {
                        let toks = self.toks.range(i + 1, stop);
                        let text = |k: usize| String::from_utf8_lossy(self.tok_text(toks[k])).trim_start_matches("r#").to_string();
                        crate::preload::use_tree(&text, &toks, 0, toks.len(), &[], module, &crate::macros::UseVis::Private, &mut uses);
                        i = stop;
                    }
                }
                i += 1;
            }
            s.scanned = n;
            for u in uses {
                match u.bind {
                    Some(b) => { s.binds.insert(b); }
                    None if !s.globs.contains(&u.path) => { s.globs.push(u.path); s.glob_hits.clear(); }
                    None => {}
                }
            }
        }
        if s.binds.contains(name) { return true; }
        if s.globs.is_empty() || !self.macros.as_ref().is_some_and(|m| m.names_proc_macro(name, kind)) { return false; }
        let key = (module.to_string(), name.to_string(), kind as u8);
        if let Some(&hit) = s.glob_hits.get(&key) { return hit; }
        let hit = self.macros.as_ref().is_some_and(|m| {
            let globs: Vec<_> = s.globs.iter().map(|path| crate::macros::UseItem { module: module.to_string(), path: path.clone(), bind: None, vis: crate::macros::UseVis::Private }).collect();
            m.proc_macro_import(&self.krate, module, &globs, name, kind).is_some()
        });
        s.glob_hits.insert(key, hit);
        hit
    }

    /// rustc_resolve: the positions that take only non-macro attributes (struct-pattern fields,
    /// match arms, struct-expression fields) reject the built-in attribute macros.
    fn non_macro_attrs(&self, attrs: &[Attr]) -> PResult<()> {
        for a in attrs {
            let (lo, hi) = (a.toks.lo as usize, a.toks.hi as usize);
            if hi <= lo || (self.toks.lo_at(lo) as usize) >= self.src.len() { continue; }
            if hi > lo + 1 && !matches!(self.toks.kind_at(lo + 1), T::OpenParen | T::Eq) { continue; }
            let name = String::from_utf8_lossy(self.tok_text(self.toks.at(lo))).into_owned();
            if matches!(name.as_str(), "test" | "bench" | "test_case" | "derive" | "global_allocator" | "cfg_eval" | "alloc_error_handler" | "derive_const") {
                return Err(PErr { pos: self.toks.lo_at(lo), msg: format!("expected non-macro attribute, found attribute macro `{name}`") });
            }
        }
        Ok(())
    }

    /// rustc_resolve: `#[no_implicit_prelude]` (edition 2018 and later; 2015 injects `#[macro_use] extern
    /// crate std`, which it leaves) hides the std prelude's macros from a plain-name call in written code,
    /// unless the file defines or imports one of that name.
    pub(super) fn no_prelude_hides(&self, path: &Path, name: &str) -> bool {
        let Some(m) = self.macros.as_ref() else { return false };
        let seg = match self.ast.segs(path.segs) {
            [seg] if !path.global() => seg,
            _ => return false,
        };
        if self.no_prelude == 0 || self.edition < 2018 || (self.ast.seg_name(*seg).lo as usize) >= self.src.len()
            || !STD_PRELUDE_MACROS.contains(&name) || self.name_imported(name, self.pos) {
            return false;
        }
        !m.has_program_macro(name)
    }

    /// A call of one of std's expression-only macros (`todo!`, `format!`, `assert!` ..) by its plain name
    /// or `std::` / `core::` path, that no `macro_rules!` of the name shadows.
    fn no_item_macro(&self, path: &Path) -> bool {
        const EXPR_MACROS: &[&str] = &[
            "format_args", "format", "print", "println", "eprint", "eprintln", "write", "writeln", "panic", "unreachable", "todo",
            "unimplemented", "assert", "assert_eq", "assert_ne", "debug_assert", "debug_assert_eq", "debug_assert_ne", "vec", "smallvec", "dbg",
            "matches", "concat", "stringify", "line", "column", "file", "module_path", "env", "option_env", "include_str", "include_bytes", "cfg",
        ];
        let segs = self.ast.segs(path.segs);
        let Some(last) = segs.last() else { return false };
        let ok_path = match segs.len() {
            1 => !path.global(),
            2 => matches!(self.seg_bytes(segs[0]), b"std" | b"core" | b"alloc" | b"smallvec"),
            _ => false,
        };
        let name = String::from_utf8_lossy(self.seg_bytes(*last)).trim_start_matches("r#").to_string();
        ok_path && EXPR_MACROS.contains(&name.as_str()) && self.rules_macro(path).map_or(true, |d| d.builtin != 0)
            && !self.name_imported(&name, self.pos)
    }

    /// Where each unbraced arm (`pred => expr,`) of the `cfg_select!` in tokens `[lo, hi)` ends. rustc
    /// parses the arm as an expression (cfg_select.rs `parse_token_tree`), so a comma inside it (generic
    /// arguments, closure parameters) does not end the arm. An arm that does not parse is left out: the
    /// expansion then reads it up to its first comma and the parse of that reports the error.
    fn cfg_select_arm_ends(&mut self, lo: usize, hi: usize) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        let mut i = lo;
        while i < hi {
            while i < hi && self.toks.kind_at(i) != T::FatArrow { i += 1; }
            i += 1;
            if i >= hi { break; }
            if self.toks.kind_at(i) == T::OpenBrace {
                match self.tok_close_of(i, hi) {
                    Some(c) => i = c + 1,
                    None => break,
                }
            } else {
                // a look ahead: the measuring parse leaves nothing behind (its AST nodes, the items
                // and scopes a macro call in the arm would add, the `>>` it splits)
                let at = i;
                let (ok, end) = self.look_ahead(|p| {
                    p.pos = at;
                    let ok = p.parse_stripped(|p| p.expr().map(|_| ())).is_ok();
                    (ok, p.pos)
                });
                if !ok || end <= i || end > hi { break; }
                out.push((i, end));
                i = end;
            }
            if i < hi && self.toks.kind_at(i) == T::Comma { i += 1; }
        }
        out
    }

    /// The arms of a `cfg_select!` that were not chosen are parsed as the chosen one is (rustc cfg_select.rs):
    /// their syntax errors are reported. `how`: 0 an expression, 1 statements, 2 items. An arm
    /// written without braces (`pred => expr,`) is one expression, ended by its comma or the call's
    /// end wherever the call stands (rustc parses it with `parse_expr` before it knows the position;
    /// parsed as statements it ran into the comma: relax issue 121); anything after it is an error.
    fn parse_cfg_select_rest(&mut self, rest: Vec<(usize, usize)>, how: u8) -> PResult<()> {
        if rest.is_empty() || self.cfg_out > 0 { return Ok(()); }
        for (lo, hi) in rest {
            let save = self.pos;
            let unbraced = lo > 0 && self.toks.kind_at(lo - 1) == T::FatArrow;
            self.pos = lo;
            let r = self.parse_stripped(|p| {
                match how {
                    _ if unbraced => {
                        if lo < hi {
                            p.expr()?;
                            if p.pos < hi { return p.err("expected `,` after a `cfg_select!` arm's expression"); }
                        }
                    }
                    0 => { p.expr()?; }
                    1 => { let mut v = Vec::new(); while p.pos < hi { p.block_stmts_step(&mut v)?; } }
                    _ => { p.items_until(T::CloseBrace)?; }
                }
                Ok(())
            });
            self.pos = save;
            r?;
        }
        Ok(())
    }

    fn push_rules_scope(&mut self) -> u32 {
        let id = self.next_scope;
        self.next_scope += 1;
        self.scope_stack.push(id);
        id
    }

    /// rustc legacy scope: is the written `macro_rules!` `d` in scope at the cursor
    /// (its enclosing block / module without `#[macro_use]` still open)? Anything not known to be
    /// out of scope counts as in scope.
    fn rules_in_textual_scope(&self, d: &crate::macros::MacroDef, mut at: u32) -> bool {
        if d.builtin != 0 || d.exported { return true; }
        if self.bctx.as_ref().is_some_and(|c| c.path != d.def_file) {
            // A macro handed out of a file module enters the parent only after
            // its `mod` declaration. Definition offsets belong to the child;
            // use the module boundaries and this call's authored position.
            let mut invocation = at;
            while invocation as usize >= self.src.len() {
                let Some(call) = region_of(self.exp_map.view(), invocation).filter(|&call| call < invocation) else { break; };
                invocation = call;
            }
            return self.macros.as_ref().and_then(|m| m.table.crates.get(&self.krate))
                .map_or(true, |c| c.in_textual_scope(d, &self.cur_module(),
                    ((invocation as usize) < self.src.len()).then_some(invocation)));
        }
        // Expansion text is appended after the source, not after every written
        // definition in lexical scope. Compare a written definition against the
        // expansion's invocation (following nested expansions), otherwise a later
        // block-local macro can capture an earlier expanded call of the same name.
        // Definitions made by expansions retain their synthetic ordering below.
        if (d.def_pos as usize) < self.src.len() {
            while at as usize >= self.src.len() {
                let Some(call) = region_of(self.exp_map.view(), at).filter(|&call| call < at) else { break; };
                at = call;
            }
        }
        let pos = if (at as usize) < self.src.len() { d.scope_pos.unwrap_or(d.def_pos) } else { d.def_pos };
        if (pos as usize) >= self.src.len() || !self.bctx.as_ref().is_some_and(|c| c.path == d.def_file) {
            return true;
        }
        // defined further down: not in scope yet
        if pos > at {
            return false;
        }
        match self.rule_scopes.iter().rev().find(|r| r.0 == d.def_pos) {
            Some(&(_, s)) => s == 0 || self.scope_stack.contains(&s),
            None => true,
        }
    }

    fn rules_macro(&self, path: &Path) -> Option<crate::macros::MacroRef> {
        let r = self.rules_macro_inner(path);
        // RELAX_TRACE=macnone:<name>: every unresolved call of a macro whose name contains <name>
        if r.is_none() {
            if let Some(want) = crate::preload::relax_trace().and_then(|t| t.split(',').find_map(|x| x.strip_prefix("macnone:"))) {
                if let Some(seg) = self.ast.segs(path.segs).last() {
                    let name = String::from_utf8_lossy(self.seg_bytes(*seg)).to_string();
                    if name.contains(want) {
                        let segs: Vec<String> = self.ast.segs(path.segs).iter().map(|s| String::from_utf8_lossy(self.seg_bytes(*s)).to_string()).collect();
                        let externs = self.macros.as_ref().and_then(|m| m.table.crates.get(&self.krate).map(|c| c.externs.iter().filter(|(k, _)| k.contains("futures")).map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>()));
                        eprintln!("macnone {}! path {:?} global {} crate {} lazy_part {} macros {} in_world {} builder {} externs {:?} bang(futures_util) {:?}", name, segs, path.global(), self.krate, self.lazy_part, self.macros.is_some(),
                            crate::macro_reg::in_world(), crate::macro_reg::world_builder(), externs, crate::macro_reg::bang_index_for("futures_util", &name));
                    }
                }
            }
        }
        r
    }

    fn rules_macro_inner(&self, path: &Path) -> Option<crate::macros::MacroRef> {
        let m = self.macros.as_ref()?;
        let seg = self.ast.seg_name(*self.ast.segs(path.segs).last()?);
        let name = String::from_utf8_lossy(self.bytes(seg.lo, seg.hi)).trim_start_matches("r#").to_string();
        if path.segs.len() == 1 && !path.global() && (seg.lo as usize) < self.src.len() {
            if let Some(c) = self.bctx.as_ref() { crate::macros::uses::plain_macro_call(&c.path, seg.lo, &name); }
        }
        // a skipped body calls only built-ins (body_outline checked each call where it was)
        if self.lazy_part {
            let d = crate::builtins::builtin_macro_def(&name);
            if d.is_none() && crate::preload::relax_trace().is_some_and(|t| t.split(',').any(|x| x == "macmiss")) {
                eprintln!("macmiss {}! in a lazily parsed body of crate {} (only built-ins resolve there)", name, self.krate);
            }
            return d;
        }
        // `dep::m!` / `crate::m!` / `$crate::m!` (expanded as `::dep::m!` or `crate::m!`): the
        // module part, resolved like an item path
        let mut mpath: Vec<String> = Vec::new();
        if path.global() {
            mpath.push(String::new());
        }
        for f in &self.ast.segs(path.segs)[..path.segs.len() - 1] {
            mpath.push(match self.ast.seg_kind(*f) {
                SegKind::Crate => "crate".to_string(),
                SegKind::Super => "super".to_string(),
                SegKind::SelfValue => "self".to_string(),
                _ => String::from_utf8_lossy(self.seg_bytes(*f)).trim_start_matches("r#").to_string(),
            });
        }
        // `::__relax_crate_x::m!` is `$crate::m!` of crate x
        if mpath.len() >= 2 && mpath[0].is_empty() && mpath[1].starts_with("__relax_crate_") {
            mpath.remove(0);
        }
        let module = self.cur_module();
        let qual = mpath.iter().find(|x| !x.is_empty()).cloned();
        let qual = qual.map(|q| q.strip_prefix("__relax_crate_").map(|x| x.to_string()).unwrap_or(q));
        if qual.is_none() && !path.global() && self.no_prelude_hides(path, &name) {
            return None;
        }
        let mut r = m.lookup(&name, &self.krate, &mpath, &module);
        // A macro imported from another module keeps its path-based binding after
        // that module's textual scope closes. Only textual candidates participate
        // in the block-scope fallback below.
        let textual = |d: &crate::macros::MacroDef| m.table.crates.get(&self.krate)
            .map_or(true, |c| c.in_textual_scope(d, &module, None));
        // rustc legacy scope: a plain-name call sees the innermost macro_rules! of the name whose block or
        // module is still open; the lookup returns the latest definition, which may be one a closed block
        // (or a later definition) shadowed it with
        if qual.is_none() && !path.global() && r.as_ref().is_some_and(|d| d.krate == self.krate && textual(d) && !self.rules_in_textual_scope(d, seg.lo)) {
            let all = m.table.defs.get(&name).into_iter().flatten().chain(m.local.iter());
            let seen: Vec<_> = all.filter(|x| x.name == name && x.krate == self.krate && textual(x)).collect();
            r = seen.iter().rev().find(|x| self.rules_in_textual_scope(x, seg.lo)).map(|x| (*x).clone())
                .or_else(|| m.lookup_after_textual(&name, &self.krate, &module));
        }
        // textual scope (`macro_rules!` is visible only after its definition): a plain-name call of a
        // macro this file defines further down is not in scope (check only; the call must be written
        // code, not an expansion)
        let out_of_scope = r.as_ref().is_some_and(|d| {
            let written = qual.is_none() && d.builtin == 0 && !d.exported && textual(d) && (seg.lo as usize) < self.src.len();
            // defined further down in this file (textual scope: only after its definition)
            let pos = d.scope_pos.unwrap_or(d.def_pos);
            let later = written && self.bctx.as_ref().is_some_and(|c| c.path == d.def_file) && seg.lo < pos && (pos as usize) < self.src.len();
            // its block or module closed (rustc legacy scope) and no other one of the name is in scope
            let closed = written && !self.rules_in_textual_scope(d, seg.lo)
                && !m.table.defs.get(&name).into_iter().flatten().chain(m.local.iter()).any(|x| x.name == name && textual(x) && self.rules_in_textual_scope(x, seg.lo));
            (later || closed) && !self.name_imported(&name, self.pos)
        });
        if out_of_scope {
            r = None;
        }
        // Parser-local definitions are preferred by the position-free lookup.
        // A later file module can nevertheless shadow one of them. Compare only
        // its known textual bindings here; keep same-file/generated precedence
        // and qualified or imported bindings on their existing paths.
        if qual.is_none() && !path.global() {
            if let (Some(selected), Some(context), Some(modules)) =
                (r.as_ref(), self.bctx.as_ref(), m.table.crates.get(&self.krate))
            {
                if selected.name == name && selected.krate == self.krate && textual(selected) && self.rules_in_textual_scope(selected, seg.lo) {
                    let mut best = selected.clone();
                    let mut key = None;
                    for candidate in m.table.defs.get(&name).into_iter().flatten().chain(m.local.iter()).rev() {
                        if candidate.name != name || candidate.krate != self.krate || candidate.def_file == context.path
                            || !textual(candidate) || !self.rules_in_textual_scope(candidate, seg.lo) { continue; }
                        if let Some(next) = modules.textual_binding_key(candidate, &module) {
                            // Allocate position chains only for an actual foreign
                            // comparison. An unknown selected binding keeps precedence.
                            if key.is_none() { key = modules.textual_binding_key(&best, &module); }
                            let Some(previous) = key.as_ref() else { break; };
                            if next > *previous { key = Some(next); best = candidate.clone(); }
                        }
                    }
                    r = Some(best);
                }
            }
        }
        // a module-relative path (`crate::m!`, `self::m!`, `::k::m!`) to this crate's `#[macro_export]` macro:
        // a macro-expanded one is the lint macro_expanded_macro_exports_accessed_by_absolute_paths (lint_early)
        if qual.is_some() || path.global() {
            if let (Some(d), Some(c)) = (r.as_ref(), self.bctx.as_ref()) {
                // (rustc: the binding found in the module is the macro's own, in the crate root; a path
                // through an import of it finds the import)
                if d.builtin == 0 && d.exported && d.krate == self.krate && d.name == name && self.names_crate_root(&mpath) {
                    crate::macros::uses::abs_path_macro_call(&c.path, seg.lo, d);
                }
            }
        }
        // Relax's built-in macros (builtins.rs) when no macro_rules! of that name is visible
        let mut full_path = mpath.clone();
        full_path.push(name.clone());
        let qualified = qual.is_some() || path.global();
        let prelude_shadowed = STD_PRELUDE_MACROS.contains(&name.as_str())
            && (m.builtin_macro(&self.krate, &module, &full_path).is_some()
                || (!qualified && self.no_prelude == 0 && !self.name_imported(&name, self.pos)));
        let bdef = if prelude_shadowed {
            crate::builtins::builtin_macro_def(&name)
        } else if qualified && crate::builtins::builtin_macro_def(&name).is_some() {
            m.reaches_builtin(&self.krate, &module, &full_path)
                .then(|| crate::builtins::builtin_macro_def(&name))
                .flatten()
        } else {
            let scope_krate = qual.as_deref()
                .filter(|&q| !matches!(q, "crate" | "self" | "super" | "std" | "core" | "alloc"))
                .and_then(|q| m.table.crates.get(&self.krate).and_then(|c| c.externs.get(q)).map(|s| s.as_str()).or(Some(q)))
                .unwrap_or(&self.krate);
            // A path names a proc macro through the imports it crosses, a rename among them
            // (rustc resolves a macro path as any other): `time::serde::format_description!` is
            // `pub use time_macros::serde_format_description as format_description;`, not the
            // `format_description` time_macros also has ("unexpected token: ,"). A path the
            // imports do not lead through keeps the macro of that name the crate can see. (Only
            // for a call no macro_rules! answered: the walk is per call.)
            let renamed = (r.is_none() && qual.is_some() && crate::builtins::builtin_macro_def(&name).is_none())
                .then(|| m.proc_macro_path(&self.krate, &module, &full_path, crate::macro_reg::Kind::Bang, &mut Default::default())).flatten()
                .filter(|entry| entry.fname != name)
                .and_then(|entry| crate::builtins::hosted_macro_def(&entry));
            renamed.or_else(|| crate::builtins::macro_def_for(scope_krate, &name))
        };
        // RELAX_TRACE=macmiss: a qualified macro path that resolves to nothing (the call stays
        // unexpanded and its body's check reports it as not supported)
        if r.is_none() && bdef.is_none() && qual.is_some() && crate::preload::relax_trace().is_some_and(|t| t.split(',').any(|x| x == "macmiss")) {
            eprintln!("macmiss {}! in crate {} module {:?} path {:?} lazy_part {} externs {:?}", name, self.krate, module, mpath, self.lazy_part,
                qual.as_deref().and_then(|q| m.table.crates.get(&self.krate).and_then(|c| c.externs.get(q))));
        }
        match r {
            Some(d) => Some(crate::builtins::override_rules(&self.session.options, d)),
            None => bdef.or_else(|| {
                // a macro this crate imported under another name (`use std::{eprintln as log_error}`)
                let own = matches!(qual.as_deref(), None | Some("crate") | Some("self") | Some("super")) || qual.as_deref() == Some(self.krate.as_str());
                let (q, target) = if own { m.table.alias(&self.krate, &name)?.clone() } else { return None };
                // the aliases are the crate's, from every module's imports: the import must be one
                // the calling module sees in the module the path names (its own for a plain
                // name). A macro the crate root re-exports is not in scope in a module that does
                // not import it: rustc says "cannot find macro" there.
                if !m.import_binds(&self.krate, &module, &mpath, &name) {
                    // RELAX_TRACE=macscope: each call the crate's import of the name does not reach
                    if (seg.lo as usize) < self.src.len() && crate::preload::relax_trace().is_some_and(|t| t.split(',').any(|x| x == "macscope")) {
                        let line = self.src[..seg.lo as usize].iter().filter(|&&b| b == b'\n').count() + 1;
                        eprintln!("macscope {}:{}: {}! in module {} of crate {}: its import is not in scope here", self.bctx.as_ref().map_or("?", |c| c.path.as_str()), line, name, module, self.krate);
                    }
                    // A path names its module: the import there may be one an expansion of a file
                    // the load has not read yet writes (`crate::made::inner::seven!()` before
                    // `made`'s `pub(crate) use seven_inner as seven;`). That call is a lookup that
                    // found nothing, left for the load's parse with the crate outline, as
                    // `made::inner::seven!()` is; a plain name's scope is the module's own.
                    // A prelude macro's name the crate imports in another module (`use
                    // input::ime_config as cfg;`, a module in its own namespace) is still the
                    // prelude's macro here, as rustc resolves it: no miss for it.
                    let prelude = self.no_prelude == 0 && STD_PRELUDE_MACROS.contains(&name.as_str());
                    if qual.is_none() && !path.global() && !prelude { self.macro_scope_miss.set(seg.lo); }
                    return None;
                }
                let q2 = match q.as_str() {
                    "std" | "core" | "alloc" | "" => None,
                    "crate" | "self" | "super" => Some("crate"),
                    other if other == self.krate => Some("crate"),
                    other => Some(other),
                };
                // the dep's own re-export under that name (`pub use crate::{__trace as trace}`)
                let dep_alias = || -> Option<crate::macros::MacroRef> {
                    let dep = q2.filter(|q| *q != "crate")?;
                    let dep_key = m.table.crates.get(&self.krate)
                        .and_then(|c| c.externs.get(dep))
                        .map(|s| s.as_str())
                        .unwrap_or(dep);
                    let (dq, dt) = m.table.alias(dep_key, &target)?.clone();
                    let dq2 = match dq.as_str() {
                        "crate" | "self" | "super" | "" => dep.to_string(),
                        other => other.to_string(),
                    };
                    m.lookup(&dt, &self.krate, &[dq2.clone()], &module)
                };
                let q2v: Vec<String> = q2.map(|q| vec![q.to_string()]).unwrap_or_default();
                match m.lookup(&target, &self.krate, &q2v, &module).or_else(dep_alias) {
                    Some(d) => Some(crate::builtins::override_rules(&self.session.options, d)),
                    // a name imported as it is (`use dep::{trace}`) that is no macro there
                    None if target == name => None,
                    None => {
                        let target_def = if matches!(q.as_str(), "std" | "core" | "alloc") {
                            crate::builtins::builtin_macro_def(&target)
                        } else {
                            let tk = q2.filter(|&k| k != "crate")
                                .and_then(|dep| m.table.crates.get(&self.krate).and_then(|c| c.externs.get(dep)).map(|s| s.as_str()).or(Some(dep)))
                                .unwrap_or(&self.krate);
                            crate::builtins::macro_def_for(tk, &target)
                        };
                        match target_def {
                            Some(d) => Some(d),
                            // a std macro Relax handles by its name (format family, assert, ..),
                            // imported from std/core/alloc or from the prelude (`use vec as v;`: a
                            // one-segment path, whose first segment `q` is the target itself): the
                            // alias forwards its tokens to it, as `alias!(..)` => `target!(..)`
                            None if !STD_PRELUDE_MACROS.contains(&name.as_str())
                                && (matches!(q.as_str(), "std" | "core" | "alloc") || q == target)
                                && (STD_PRELUDE_MACROS.contains(&target.as_str())
                                    || matches!(target.as_str(), "asm" | "global_asm" | "naked_asm" | "assert_matches" | "debug_assert_matches" | "const_format_args")) => m.forwarding_def(&name, &self.krate, &target),
                            None => None,
                        }
                    }
                }
            }),
        }
    }

    fn strip_synth_paren_wrap(&self, mut toks: TokRange) -> TokRange {
        while toks.hi >= toks.lo + 2
            && self.toks.kind_at(toks.lo as usize) == T::OpenParen
            && self.toks.kind_at(toks.hi as usize - 1) == T::CloseParen
            && self.synth_parens.contains(&{ self.toks.lo_at(toks.lo as usize) })
        {
            let mut depth = 0i32;
            let mut wraps_all = true;
            for i in toks.lo as usize..toks.hi as usize - 1 {
                match self.toks.kind_at(i) {
                    T::OpenParen | T::OpenBracket | T::OpenBrace => depth += 1,
                    T::CloseParen | T::CloseBracket | T::CloseBrace => {
                        depth -= 1;
                        if depth == 0 { wraps_all = false; break; }
                    }
                    _ => {}
                }
            }
            if !wraps_all || depth != 1 { break; }
            toks.lo += 1;
            toks.hi -= 1;
        }
        toks
    }

    /// rustc_builtin_macros util.rs: get_exprs_from_tts / expr_to_spanned_string fully expand
    /// each expression before inspecting its literal. stringify! keeps its input unexpanded.
    fn eager_macro_arg(&mut self, toks: TokRange) -> PResult<TokRange> {
        let toks = self.strip_synth_paren_wrap(toks);
        let save = self.pos;
        self.pos = toks.lo as usize;
        let r = (|| {
            if toks.lo == toks.hi || !self.mac_ahead() { return Ok(toks); }
            let call_lo = self.lo();
            let path = self.path(true)?;
            self.expect(T::Not)?;
            let (_, args) = self.delim_tt()?;
            if self.pos != toks.hi as usize { return Ok(toks); }
            let def = self.rules_macro(&path).or_else(|| {
                if self.macros.is_some() { return None; }
                let seg = self.ast.segs(path.segs).last()?;
                crate::builtins::builtin_macro_def(&String::from_utf8_lossy(self.seg_bytes(*seg)))
            });
            let Some(def) = def else { return Ok(toks); };
            let save_expr = self.include_as_expr;
            self.include_as_expr = true;
            let start = self.expand_call(&def, args, call_lo);
            self.include_as_expr = save_expr;
            let start = start?;
            let end = self.toks.len() - 1;
            // in_expansion keeps every call in the chain on expand_call_inner's depth check
            // (rustc_expand expand.rs: MacroExpander::expand_invoc).
            self.in_expansion(start, |p| {
                let value = p.eager_macro_arg(TokRange { lo: start as u32, hi: end as u32 })?;
                p.pos = end;
                Ok(value)
            })
        })();
        self.pos = save;
        r
    }

    /// Expand literal arguments before the built-in folds them, without another synthetic call.
    fn eager_builtin_args(&mut self, toks: TokRange, call_lo: u32) -> PResult<TokRange> {
        let (lo, hi) = (toks.lo as usize, toks.hi as usize);
        let mut args = Vec::new();
        let mut depth = 0i32;
        let mut s = lo;
        for i in lo..hi {
            match self.toks.kind_at(i) {
                T::OpenParen | T::OpenBracket | T::OpenBrace => depth += 1,
                T::CloseParen | T::CloseBracket | T::CloseBrace => depth -= 1,
                T::Comma if depth == 0 => {
                    args.push((s, i));
                    s = i + 1;
                }
                _ => {}
            }
        }
        if hi > s { args.push((s, hi)); }
        let mut any = false;
        for (a, z) in &mut args {
            let value = self.eager_macro_arg(TokRange { lo: *a as u32, hi: *z as u32 })?;
            any |= value.lo as usize != *a;
            (*a, *z) = (value.lo as usize, value.hi as usize);
        }
        if !any { return Ok(toks); }
        let mut w = TokText::default();
        for (k, &(a, z)) in args.iter().enumerate() {
            if k > 0 { w.word(T::Comma, ","); w.s.push(' '); }
            if a == z { continue; }
            let lo = self.toks.lo_at(a);
            let hi = self.toks.at(z - 1).hi;
            let rtoks: Vec<Tok> = (a..z).map(|i| { let t = self.toks.at(i); Tok { kind: t.kind, lo: t.lo - lo, hi: t.hi - lo } }).collect();
            w.append(&String::from_utf8_lossy(self.bytes(lo, hi)), &rtoks);
        }
        if hi > lo && self.toks.kind_at(hi - 1) == T::Comma { w.word(T::Comma, ","); }
        let start = self.expand_toks(&w.s, &w.toks, call_lo);
        Ok(TokRange { lo: start as u32, hi: (self.toks.len() - 1) as u32 })
    }

    /// Expands a call: appends the expansion's tokens (ending in Eof) and returns their start.
    /// The position bits of a late input read now (sip LATE_HOLE, LATE_ITEMS; none: interface).
    /// `literal`: the read becomes a literal (include_str!, include_bytes!, env!), which defines no
    /// item; an `include!` in a hole body could (an impl other crates see), so it is no hole read.
    pub(crate) fn late_flags(&self, literal: bool) -> u8 {
        if self.hole_body && literal { crate::sip::LATE_HOLE } else if self.item_macro { crate::sip::LATE_ITEMS } else { 0 }
    }

    fn expand_call(&mut self, def: &crate::macros::MacroDef, toks: TokRange, call_lo: u32) -> PResult<usize> {
        self.expand_call_inner(def, toks, call_lo)
    }

    /// The `#![recursion_limit = ".."]` of this file's inner attributes.
    fn written_recursion_limit(&self) -> Option<u32> {
        if let Some(v) = self.rec_limit.get() { return v; }
        let v = self.read_recursion_limit();
        self.rec_limit.set(Some(v));
        v
    }

    fn read_recursion_limit(&self) -> Option<u32> {
        self.ast.root_attrs.iter().find_map(|a| {
            if a.toks.hi == a.toks.lo + 3 && self.tok_text(self.toks.at(a.toks.lo as usize)) == b"recursion_limit" && self.tok_text(self.toks.at(a.toks.lo as usize + 1)) == b"=" {
                std::str::from_utf8(self.tok_text(self.toks.at(a.toks.lo as usize + 2))).ok()?.trim_matches('"').parse().ok()
            } else { None }
        }).or_else(|| self.macros.as_ref()?.table.crates.get(&self.krate)?.recursion_limit)
    }

    fn expand_call_inner(&mut self, def: &crate::macros::MacroDef, toks: TokRange, call_lo: u32) -> PResult<usize> {
        // rustc_expand expand.rs: expand_invoc checks nested expansion depth (top-level: 1).
        // rustc_interface limits.rs: get_recursion_limit defaults to 128.
        if self.exp_depth + 1 > self.written_recursion_limit().unwrap_or(128) {
            return Err(PErr { pos: call_lo, msg: format!("recursion limit reached while expanding `{}!`", def.name) });
        }
        let trace = crate::preload::relax_trace().map_or(false, |t| t.split(',').any(|p| p.strip_prefix("expand:").map_or(false, |n| def.name.contains(n))));
        use crate::builtins::Builtin as B;
        let call_hi = self.toks.at(toks.hi as usize).hi;
        let toks = if def.builtin < crate::builtins::HOSTED && matches!(crate::builtins::from_id(def.builtin), B::Concat | B::Env | B::OptionEnv | B::Include | B::IncludeStr | B::IncludeBytes) {
            self.exp_depth += 1;
            let args = if matches!(crate::builtins::from_id(def.builtin), B::Include | B::IncludeStr | B::IncludeBytes) {
                crate::builtins::naming_a_file(|| self.eager_builtin_args(toks, call_lo))
            } else { self.eager_builtin_args(toks, call_lo) };
            self.exp_depth -= 1;
            args?
        } else { toks };
        if def.builtin != 0 {
            // built-in / hosted proc macro: tokens (its output is not re-lexed)
            let b = def.builtin;
            if b < crate::builtins::HOSTED && crate::builtins::from_id(b) == B::CfgSelect {
                let ends = self.cfg_select_arm_ends(toks.lo as usize, toks.hi as usize);
                *self.cfg_select_ends.borrow_mut() = ends;
            }
            let x = match crate::preload::timed_named(4, &def.name, || crate::builtins::expand(self, b, toks.lo as usize, toks.hi as usize, call_lo, call_hi)) {
                Ok(x) => x,
                // the error stays at the call (`compile_error!`): an expression's with the fn
                // that contains it, an item's with the module; the file still loads
                Err(m) => {
                    let semi = if crate::builtins::is_item_level(b) { ";" } else { "" };
                    crate::builtins::Expansion::from_buf(crate::tokbuf::TokBuf::compile_error(self.edition, &format!("`{}!`: {}", def.name, m), !semi.is_empty()))
                }
            };
            // RELAX_TRACE=expand:<macro name> prints expansions (debugger-free macro debugging)
            if trace {
                eprintln!("expand {}! => {}", def.name, x.text);
            }
            // output identifiers keep their input tokens' positions (hygiene contexts: a
            // fragment forwarded into a proc macro by a macro_rules stays the caller's)
            self.append_origins(&x, call_lo);
            return Ok(self.expand_toks(&x.text, &x.toks, call_lo));
        }
        let _profile = crate::load_profile::span(self.session.runtime.profile, "macro-rules-output", &def.name);
        let key = crate::parse_work::rules_key(self, def, call_lo, self.toks.at(toks.hi as usize).hi);
        let (text, rtoks, origins, bodies, groups, metas) = if let Some(x) = crate::parse_work::get_rules(&key).filter(|_| !crate::macros::uses::recording()) { x } else {
            if crate::macros::uses::recording() { crate::macros::uses::synth_clear(); }
            let exp_len = self.exp_map.len();
            let ext_len = self.ext.len();
            let x = crate::preload::timed_named(2, &def.name, || self.expand_rules(def, toks.lo as usize, toks.hi as usize)).map_err(|e| {
                if trace {
                    eprintln!("expand {}! failed in {} using {}:{} module {}: {}", def.name, self.cur_module(), def.def_file, def.def_pos, def.def_mod, e.msg);
                    eprintln!("expand input: {}", self.toks.range(toks.lo as usize, toks.hi as usize).iter().map(|t| String::from_utf8_lossy(self.tok_text(*t)).into_owned()).collect::<Vec<_>>().join(" "));
                }
                // at the input token no arm matched (rustc failed_to_match_macro), else the call
                PErr { pos: e.at.unwrap_or(call_lo), msg: e.msg }
            })?;
            // Skip caching when matching mutated parser buffers (e.g., doc-comment desugaring
            // appends to `ext` and `exp_map`); a cache hit would omit those mutations and shift
            // later expansion offsets.
            if self.exp_map.len() == exp_len && self.ext.len() == ext_len {
                crate::parse_work::put_rules(key, &x);
            }
            x
        };
        if trace {
            // RELAX_TRACE=expand:<macro name>: the expansion, where it was called, at what depth and
            // on which thread; `bt` among the trace words adds a backtrace (which pass expands it)
            let thr = std::thread::current();
            eprintln!("expand {}! @{} base={} depth={} thr={} => {}", def.name, call_lo, self.src.len() + self.ext.len(), self.exp_depth, thr.name().unwrap_or("?"), text);
            if crate::preload::relax_trace().map_or(false, |t| t.split(',').any(|x| x == "bt")) {
                let bt = std::backtrace::Backtrace::force_capture().to_string();
                let frames: Vec<String> = bt.lines().filter(|l| l.contains("relax_") || l.contains("makepad")).filter(|l| !l.trim_start().starts_with("at ")).take(40).map(|l| l.trim().to_string()).collect();
                eprintln!("expand-bt {}! @{}: {}", def.name, call_lo, frames.join(" | "));
            }
        }
        let base = (self.src.len() + self.ext.len()) as u32;
        if crate::macros::uses::recording() {
            let offs = crate::macros::uses::synth_take();
            for &off in &offs {
                self.synth_parens.insert(base + off);
                self.frags.entry(base + off).or_insert(0);
            }
            crate::macros::uses::synth_flush(self.bctx.as_ref().map_or("", |c| c.path.as_str()), base, offs);
        }
        for (off, o, n) in origins {
            self.tok_origin.push((base + off, o, n));
        }
        for (a, b) in groups {
            if b & crate::macros::EMPTY_VIS != 0 {
                *self.empty_vis.entry(base + a).or_insert(0) += 1;
                continue;
            }
            const FORWARDED: u32 = crate::macros::TY_FRAG | crate::macros::PATH_FRAG | crate::macros::BLOCK_FRAG | crate::macros::STMT_FRAG | crate::macros::WRAP_PAREN;
            if b & FORWARDED != 0 {
                let kinds = self.frags.entry(base + a).or_insert(0);
                // Nested groups with the same start are emitted inner first; keep the outer kind.
                if b & crate::macros::TY_FRAG != 0 { *kinds = *kinds & !PATH_START | TY_START; }
                if b & crate::macros::PATH_FRAG != 0 { *kinds = *kinds & !TY_START | PATH_START; }
                if b & crate::macros::BLOCK_FRAG != 0 { *kinds |= BLOCK_START; }
                if b & crate::macros::STMT_FRAG == crate::macros::STMT_FRAG { *kinds |= STMT_START; }
            }
            if b & crate::macros::STMT_FRAG != crate::macros::STMT_FRAG && b & (crate::macros::EXPR_FRAG | crate::macros::LIT_FRAG) != 0 {
                self.meta_frags.insert(base + a, if b & crate::macros::EXPR_FRAG != 0 { "expr" } else { "literal" });
            }
            if b & crate::macros::WRAP_PAREN != 0 {
                self.synth_parens.insert(base + a);
            }
            if b & crate::macros::META_ONLY == 0 {
                self.frag_groups.insert(base + a, base + (b & !crate::macros::FRAG_FLAGS));
            }
        }
        let here = self.bctx.as_ref().map(|c| c.path.as_str()).unwrap_or("");
        let same_file = !def.def_file.is_empty() && def.def_file == here;
        let def_pos = if same_file { def.def_pos } else { u32::MAX };
        // the definition's edition (rustc ExpnData::edition); a built-in has none of its own
        let edition = if def.edition == 0 { self.edition } else { def.edition };
        self.rules_exp.push((base, base + text.len() as u32, def_pos, edition));
        if def.builtin == 0 && !def.krate.is_empty() && def.krate != self.krate {
            self.foreign_rules.push((base, base + text.len() as u32, def.krate.clone()));
        }
        // a body token's position in the definition (same file only): its own context is the
        // parent of the expansion's mark (macros defined by macros)
        if same_file {
            for (off, bp, n) in bodies {
                self.body_origin.push((base + off, bp, n));
            }
            for (off, var, n) in metas {
                self.meta_origin.push((base + off, var, n));
            }
        }
        if verify_tokens() {
            let mut lexed = Vec::new();
            let ok = crate::lexer::lex(text.as_bytes(), self.edition, &mut lexed).is_ok();
            lexed.retain(|t| t.kind != T::Eof);
            let same = ok && lexed.len() == rtoks.len() && lexed.iter().zip(&rtoks).all(|(a, b)| a.kind == b.kind && a.lo == b.lo && a.hi == b.hi);
            if !same {
                let at = lexed.iter().zip(&rtoks).position(|(a, b)| !(a.kind == b.kind && a.lo == b.lo && a.hi == b.hi)).unwrap_or(lexed.len().min(rtoks.len()));
                panic!("macro_rules tokens differ from the lexed text of `{}!` at token {} (lexed {} tokens, transcribed {}): lexed {:?} transcribed {:?} near `{}`", def.name, at, lexed.len(), rtoks.len(),
                    lexed.get(at).map(|t| (t.kind, t.lo, t.hi)), rtoks.get(at).map(|t| (t.kind, t.lo, t.hi)), &text[(text.len().min(rtoks.get(at).map_or(0, |t| t.lo as usize))).saturating_sub(30)..text.len().min(rtoks.get(at).map_or(0, |t| t.hi as usize) + 30)]);
            }
        }
        Ok(self.expand_toks(&text, &rtoks, call_lo))
    }

    /// Appends an expansion given as tokens over `text` (positions relative to it; a proc
    /// macro's output, no lexing) and returns the index of its first token.
    pub fn expand_toks(&mut self, text: &str, toks: &[Tok], call_lo: u32) -> usize {
        let base = (self.src.len() + self.ext.len()) as u32;
        self.ext.extend_from_slice(text.as_bytes());
        let start = self.toks.len();
        for t in toks {
            self.toks.push(Tok { kind: t.kind, lo: t.lo + base, hi: t.hi + base });
        }
        let e = base + text.len() as u32;
        self.toks.push(Tok { kind: T::Eof, lo: e, hi: e });
        self.exp_map.push((base, e, call_lo));
        start
    }

    /// Parses an expansion that starts at token `start`; it must consume it all.
    fn in_expansion<X>(&mut self, start: usize, f: impl FnOnce(&mut Self) -> PResult<X>) -> PResult<X> {
        let rules = self.session.runtime.profile && self.rules_exp.last().map_or(false, |(lo, hi, _, _)| lo <= self.toks.lo_at(start) && self.toks.lo_at(start) < hi);
        let _profile = crate::load_profile::span(rules, "macro-rules-parse", self.bctx.as_ref().map_or("", |c| c.path.as_str()));
        let save = self.pos;
        self.pos = start;
        self.exp_depth += 1;
        let r = f(self);
        self.exp_depth -= 1;
        let at_end = self.kind() == T::Eof;
        let rest = self.lo();
        self.pos = save;
        let x = r?;
        if !at_end {
            return Err(PErr { pos: rest, msg: "macro expansion has tokens left over -- check the macro body".to_string() });
        }
        Ok(x)
    }

    /// At an item / statement start: a `macro_rules!` call (`path!(..)` / `path! { .. }` ending
    /// the item or statement) expanded and parsed with `f`.
    fn try_expand_rules<X>(&mut self, f: impl FnOnce(&mut Self, bool, bool) -> PResult<X>) -> PResult<Option<X>> {
        let as_expr = std::mem::take(&mut self.stmt_ctx);
        if self.macros.is_none() || !self.mac_ahead() {
            return Ok(None);
        }
        let save = self.pos;
        let lo = self.lo();
        let path = self.path(true)?;
        let def = match self.rules_macro(&path) {
            Some(d) => d,
            None => {
                self.pos = save;
                return Ok(None);
            }
        };
        self.expect(T::Not)?;
        let (delim, toks) = self.delim_tt()?;
        // `m!(..).method()` etc. continue as an expression: not a statement macro
        if (delim != b'{' && !matches!(self.kind(), T::Semi | T::CloseBrace | T::Eof))
            || (delim == b'{' && as_expr && matches!(self.kind(), T::Dot | T::Question))
        {
            self.pos = save;
            return Ok(None);
        }
        let trailing = delim != b'{' && (self.kind() == T::CloseBrace || (self.kind() == T::Eof && !self.expansion_semi));
        // rustc_parse `parse_stmt_mac`: a call ending its block without `;` is an expression statement,
        // expanded as one expression (an `Eof` after it is the end of an enclosing expansion: a statement),
        // in a run as in a check: the block's value is the expression's
        let tail_expr = delim != b'{' && self.kind() == T::CloseBrace && def.builtin == 0 && (lo as usize) < self.src.len();
        let had_semi = self.eat(T::Semi);
        self.include_as_expr = as_expr;
        self.item_macro = !as_expr;
        self.cfg_select_rest.borrow_mut().clear();
        let start = self.expand_call(&def, toks, lo);
        self.include_as_expr = false;
        self.item_macro = false;
        let start = start?;
        let rest = std::mem::take(&mut *self.cfg_select_rest.borrow_mut());
        let include = def.builtin < crate::builtins::HOSTED && crate::builtins::from_id(def.builtin) == crate::builtins::Builtin::Include;
        if trailing && def.builtin == 0 && crate::macros::uses::recording() {
            // a macro call ending a block is an expression (rustc_expand flat_map_stmt
            // `is_trailing_mac`): its expansion's `;` after the one expression is linted
            // the shape of the expansion only, without expanding the calls in it (rustc's
            // is_trailing_mac parse does not either): with macros on, every nested call of the
            // expansion was expanded here and again by the statement parse below, 3^depth
            // expansions for statement macros nested through blocks (nom's alt_trait_inner! /
            // succ! chains of depth 21 took every byte of memory under `makepad check`)
            let macros = self.macros.take();
            let (one_expr, semi) = self.look_ahead(|p| {
                p.pos = start;
                (p.outer_attrs().is_ok() && p.expr().is_ok() && p.kind() == T::Semi && p.nth(1) == T::Eof, p.lo())
            });
            self.macros = macros;
            if one_expr {
                let file = self.bctx.as_ref().map_or("", |c| c.path.as_str()).to_string();
                crate::macros::uses::trailing_semi(&file, semi, lo, &def.def_file);
            }
        }
        let outer = std::mem::replace(&mut self.expansion_semi, had_semi);
        let r = self.in_expansion(start, |p| f(p, include, tail_expr));
        self.expansion_semi = outer;
        let r = r?;
        self.parse_cfg_select_rest(rest, if as_expr { 1 } else { 2 })?;
        Ok(Some(r))
    }

    /// A parse that leaves no trace (a lint's look at a construct's shape): the cursor, the
    /// tokens it split, the tree and the parser's stacks, lists and flags are as they were
    /// before it, whatever it parsed or wherever it failed. The tree above all: what a look
    /// parsed stayed in the arenas, so a load that records lints (`makepad check` / `test`)
    /// numbered every later node of the file differently from a run's (a trailing macro call's
    /// expansion parsed twice: 707 exprs against 356 for std's io/error/repr_bitpacked.rs), with
    /// a second copy of every item the expansion holds. It runs on this parser, not a scratch
    /// one: it reads the token array as split so far, the fragment and interpolation tables
    /// keyed by token index, the edition and origin tables and the file's cfg context. A test
    /// build compares the whole parser (Parser::trace) before and after each look.
    fn look_ahead<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        #[cfg(test)]
        let before = self.trace();
        let (pos, undo, mark) = (self.pos, self.tok_undo.len(), self.ast.mark());
        let lens = (self.item_start.len(), self.lazy_mods.len(), self.mod_stack.len(), self.scope_stack.len(), self.rule_scopes.len(), self.extra_items.len(), self.extra_assoc_items.len(), self.pending_shape.len());
        let flags = (self.next_scope, self.no_prelude, self.in_assoc, self.in_trait, self.stmt_ctx, self.range_dots, self.include_as_expr, self.foreign_abi, self.cfg_out, self.expansion_semi, self.exp_depth, self.list_elem_at, self.expn_attrs_ungated, self.closure_inherit);
        let (pending_inner, cfg_select_rest, cfg_select_ends) = (self.pending_inner.clone(), self.cfg_select_rest.borrow().clone(), self.cfg_select_ends.borrow().clone());
        let macro_scope_miss = self.macro_scope_miss.get();
        let lit_errs = (!self.lit_errs.is_empty()).then(|| self.lit_errs.clone());
        let r = f(self);
        if let Some(v) = lit_errs { self.lit_errs = v; }
        self.pos = pos;
        // the `>>` / `>=` it split are whole again
        while self.tok_undo.len() > undo {
            let (k, t) = self.tok_undo.pop().unwrap();
            self.toks.edit(k as usize, |x| *x = t);
        }
        self.ast.undo_to(&mark);
        self.item_start.truncate(lens.0);
        self.lazy_mods.truncate(lens.1);
        self.mod_stack.truncate(lens.2);
        self.scope_stack.truncate(lens.3);
        self.rule_scopes.truncate(lens.4);
        self.extra_items.truncate(lens.5);
        self.extra_assoc_items.truncate(lens.6);
        self.pending_shape.truncate(lens.7);
        (self.next_scope, self.no_prelude, self.in_assoc, self.in_trait, self.stmt_ctx, self.range_dots, self.include_as_expr, self.foreign_abi, self.cfg_out, self.expansion_semi, self.exp_depth, self.list_elem_at, self.expn_attrs_ungated, self.closure_inherit) = flags;
        self.pending_inner = pending_inner;
        *self.cfg_select_rest.borrow_mut() = cfg_select_rest;
        *self.cfg_select_ends.borrow_mut() = cfg_select_ends;
        self.macro_scope_miss.set(macro_scope_miss);
        #[cfg(test)]
        assert_eq!(before, self.trace(), "Parser::look_ahead left a trace");
        r
    }

    /// The whole parser as text, for a test's look at whether a parse left a trace (look_ahead).
    /// Every field by name, no `..`: a field added to the parser does not compile here until it
    /// says what it shows.
    #[cfg(test)]
    fn trace(&self) -> String {
        let Parser {
            // shared and read only: the session, the file's text, its source snapshots and context
            session: _, src: _, sources: _, bctx: _,
            // caches of answers that do not change once found: the recursion limit, the token scan
            // of the file's imports
            rec_limit: _, import_summary: _, scratch, mod_stack, interp,
            toks, pos, edition, ast, lazy_bodies, lazy_auto, lazy_part, hole_body, item_macro, lazy_mods, lazy_meta: _, skeleton_fallback: _, macros, krate,
            ext, exp_map, tok_origin, token_origins, token_input, exp_depth, rules_exp, body_origin, meta_origin,
            pm_editions, no_prelude, range_dots, next_scope, in_assoc, in_trait, stmt_ctx, include_as_expr, foreign_abi, cfg_out, expansion_semi, list_elem_at, expn_attrs_ungated, closure_inherit, macro_scope_miss,
            builtin_exp,
        } = self;
        let ParserBuffers {
            item_start, path_buf: _, tok_undo, scope_stack, rule_scopes, foreign_rules, extra_items,
            extra_assoc_items, pending_inner, cfg_select_rest, cfg_select_ends, lit_errs, pending_shape,
            frag_groups, empty_vis, frags, meta_frags, synth_parens, caps: _,
        } = &scratch.0;
        fn sorted<T: Ord>(mut v: Vec<T>) -> Vec<T> { v.sort(); v }
        let toks: Vec<Tok> = (0..toks.len()).map(|i| toks.at(i)).collect();
        let frags = (sorted(frag_groups.iter().collect::<Vec<_>>()), sorted(frags.iter().collect::<Vec<_>>()),
            sorted(meta_frags.iter().collect::<Vec<_>>()), sorted(synth_parens.iter().collect::<Vec<_>>()), sorted(empty_vis.iter().collect::<Vec<_>>()));
        let interp = sorted(interp.0.map.iter().map(|(k, e)| (*k, e.0)).collect::<Vec<_>>());
        let tables = (ext.len(), exp_map.len(), tok_origin.len(), token_origins.len(), rules_exp.len(), body_origin.len(), meta_origin.len(), pm_editions.len(), foreign_rules.len());
        let shapes: Vec<_> = pending_shape.iter().map(|(r, e)| (*r, e.as_ref().map(|e| (e.pos, e.msg.clone())))).collect();
        format!("toks {toks:?}\npos {pos} edition {edition} lazy {lazy_bodies} {lazy_auto} {lazy_part} {lazy_mods:?} hole {hole_body} {item_macro} macros {} krate {krate}\n\
            tables {tables:?} token_input {token_input} exp_depth {exp_depth} builtin_exp {builtin_exp} tok_undo {tok_undo:?} frags {frags:?} interp {interp:?}\n\
            mods {mod_stack:?} scopes {scope_stack:?} {next_scope} {rule_scopes:?} no_prelude {no_prelude} range_dots {range_dots}\n\
            items {item_start:?} {extra_items:?} {extra_assoc_items:?} {pending_inner:?} {in_assoc} {in_trait} {foreign_abi:?}\n\
            stmt {stmt_ctx} {include_as_expr} {expansion_semi} {list_elem_at:?} {expn_attrs_ungated} {closure_inherit} cfg {cfg_out} {:?} {:?} {lit_errs:?} shapes {shapes:?} macro_scope_miss {}\nast {ast:?}",
            macros.is_some(), cfg_select_rest.borrow(), cfg_select_ends.borrow(), macro_scope_miss.get())
    }

    /// After the one expression of an `include!` in expression position: tokens left are the
    /// incomplete_include lint (reported at the call by the lint pass).
    fn incomplete_include_check(&self) {
        if self.kind() != T::Eof && crate::macros::uses::recording() {
            let call = self.exp_map.floor(self.lo()).map_or(0, |(_, r)| r.2);
            crate::macros::uses::incomplete_include(self.bctx.as_ref().map_or("", |c| c.path.as_str()), call);
        }
    }

    /// Moves to the end of the current macro expansion's tokens.
    fn skip_to_eof(&mut self) {
        while self.kind() != T::Eof {
            self.pos += 1;
        }
    }

    /// One statement of a block, or all statements of a statement-position macro call.
    fn block_stmts_step(&mut self, stmts: &mut Vec<Stmt>) -> PResult<()> {
        if !self.at_stmt_frag() { return self.block_stmts_inner(stmts, false); }
        let lo = self.lo();
        // rustc_parse returns an interpolated NtStmt without extending it with the next
        // statement's tokens. Reparse its exact extent, as ty_inner does for NtTy. Keep a
        // statement-position macro's full statement list, including empty expansions.
        let Some(&hi) = self.frag_groups.get(&lo) else { return self.err("statement fragment without its extent"); };
        let Some(last) = (self.pos..self.toks.len()).find(|&i| self.toks.at(i).hi == hi) else {
            return self.err("incomplete statement fragment");
        };
        let end = last + 1;
        if end >= self.toks.len() { return self.err("incomplete statement fragment"); }
        let next = self.toks.at(end);
        self.toks.edit(end, |t| *t = Tok { kind: T::Eof, lo: hi, hi });
        if let Some(kinds) = self.frags.get_mut(&lo) { *kinds &= !STMT_START; }
        let result = self.block_stmts_inner(stmts, true);
        let complete = self.pos == end;
        self.toks.edit(end, |t| *t = next);
        *self.frags.entry(lo).or_insert(0) |= STMT_START;
        result?;
        if !complete { return self.err("unexpected token in statement fragment"); }
        // A written `;` after NtStmt is a separate empty statement, not permission to
        // discard its value (rustc_parse parse_full_stmt). Leave it to the next step.
        Ok(())
    }

    fn block_stmts_inner(&mut self, stmts: &mut Vec<Stmt>, interpolated: bool) -> PResult<()> {
        if self.macros.is_some() && self.mac_ahead() {
            let save = self.pos;
            if self.stmt_macro(stmts, interpolated)? {
                return Ok(());
            }
            self.pos = save;
        }
        // `#[attrs] m! { .. }` (cfg_if's expansions are `#[cfg(..)] $crate::cfg_if! { .. }`):
        // the call is cfg-stripped before it expands (rustc_expand config.rs: a statement whose
        // #[cfg] is false is removed with its tokens), otherwise it is a statement macro
        if self.macros.is_some() && self.kind() == T::Pound {
            let save = self.pos;
            let pend0 = self.pending_shape.len();
            let attrs = self.outer_attrs()?;
            if self.mac_ahead() {
                let at = self.pos;
                let path = self.path(true)?;
                // (a removed call makes no lookup: MacroUse::failed_lookups)
                let active = self.cfg_active(&attrs);
                if !active || self.rules_macro(&path).is_some() {
                    if !active {
                        self.expect(T::Not)?;
                        let (delim, _) = self.delim_tt()?;
                        if (delim == b'{' && !matches!(self.kind(), T::Dot | T::Question)) || matches!(self.kind(), T::Semi | T::CloseBrace | T::Eof) {
                            self.eat(T::Semi);
                            self.lift_lit_errs(self.toks.lo_at(save));
                            self.pending_shape.truncate(pend0);
                            return Ok(());
                        }
                    } else {
                        self.pos = at;
                        self.record_mac_call_attrs(&attrs);
                        if self.stmt_macro(stmts, interpolated)? {
                            return Ok(());
                        }
                    }
                }
            }
            self.pending_shape.truncate(pend0);
            self.pos = save;
        }
        let s = self.stmt(interpolated)?;
        // generated items go before the statement (item order does not matter in a block; a
        // tail expression must stay last)
        for id in std::mem::take(&mut self.extra_items) {
            stmts.push(Stmt::Item(id));
        }
        stmts.push(s);
        Ok(())
    }

    /// The attributes on a macro call (makepad check): judged by the feature gates (rustc_expand
    /// check_attributes -> feature_gate::check_attribute).
    fn record_mac_call_attrs(&self, attrs: &[Attr]) {
        if attrs.is_empty() || !crate::macros::uses::recording() { return; }
        let file = self.bctx.as_ref().map_or("", |c| c.path.as_str());
        for a in attrs {
            if a.toks.hi <= a.toks.lo { continue; }
            let t = self.toks.at(a.toks.lo as usize);
            if !matches!(t.kind, T::Ident) { continue; }
            let name = String::from_utf8_lossy(self.tok_text(t)).into_owned();
            crate::macros::uses::mac_call_attr(file, t.lo, &name);
        }
    }

    /// A statement-position `macro_rules!` call at the cursor: its statements splice into the
    /// block (a `;` after the call ends a tail expression). False (cursor unspecified) when it
    /// is not one.
    fn stmt_macro(&mut self, stmts: &mut Vec<Stmt>, interpolated: bool) -> PResult<bool> {
        self.stmt_ctx = true;
        let r = self.try_expand_rules(|p, include, tail_expr| {
            let mut v = Vec::new();
            if tail_expr && !interpolated {
                return p.tail_expansion();
            }
            // `include!` in statement position is an expression: its first one, the rest of the
            // file is ignored (rustc_expand base.rs `ExpandInclude::make_expr`, lint incomplete_include)
            if include {
                let e = p.expr()?;
                p.incomplete_include_check();
                p.skip_to_eof();
                return Ok(vec![Stmt::Expr(false, e)]);
            }
            while p.kind() != T::Eof {
                // statements of the expansion may be macro calls themselves
                p.block_stmts_step(&mut v)?;
            }
            Ok(v)
        })?;
        match r {
            Some(mut v) => {
                let had_semi = self.pos > 0 && self.toks.kind_at(self.pos - 1) == T::Semi;
                if had_semi {
                    match v.last_mut() {
                        Some(Stmt::Expr(semi, _)) => *semi = true,
                        Some(Stmt::Attrs(r)) => {
                            let row = self.ast.row_mut(*r);
                            *row = AttrsStmt::new(row.attrs(), row.expr, true);
                        }
                        // rustc_expand `flat_map_stmt`: a call with a trailing `;` that expands to
                        // nothing leaves an empty statement (a block's tail stays what it was)
                        None => v.push(Stmt::Empty),
                        _ => {}
                    }
                }
                stmts.extend(v);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// The expansion of a macro call that ends a block without `;`: one expression, and a `;`
    /// after it (rustc_expand `ParserAnyMacro::make` / `ensure_complete_parse`).
    fn tail_expansion(&mut self) -> PResult<Vec<Stmt>> {
        if self.kind() == T::Eof {
            return Err(PErr { pos: self.lo(), msg: "macro expansion ends with an incomplete expression: expected expression".to_string() });
        }
        // the expression's outer attributes are configured as a statement's (rustc_expand
        // flat_map_stmt -> filter_map_expr: a false `#[cfg]` removes the expression and the
        // block has no tail; the attributes are not gated as expression attributes): parsed
        // as `stmt` parses them, a disabled expression without expanding or resolving the
        // macro calls in it, and kept as `Stmt::Attrs` for the cfg strip at load
        let pend0 = self.pending_shape.len();
        let attrs = if self.kind() == T::Pound && self.nth(1) == T::OpenBracket { self.outer_attrs()? } else { Vec::new() };
        // an expansion that is one `macro_rules` call: that call's expression can be configured
        // away too (filter_map_expr gives its invocation the OptExpr kind of this one), so it
        // expands as this call did (`warn!(..)` -> `log!(..)` -> `#[cfg(..)] { .. }`)
        if attrs.is_empty() && self.rules_call_to_end() {
            self.stmt_ctx = true;
            if let Some(v) = self.try_expand_rules(|p, _, _| p.tail_expansion())? {
                return Ok(v);
            }
        }
        let active = attrs.is_empty() || self.cfg_active(&attrs);
        if active && !self.pending_shape.is_empty() { self.check_pending_attrs()?; }
        let e = self.with_cfg_active(active, pend0, |p| p.expr())?;
        self.eat(T::Semi);
        if self.kind() != T::Eof {
            let t = String::from_utf8_lossy(self.tok_text(self.tok())).into_owned();
            return Err(PErr { pos: self.lo(), msg: format!("macro expansion ignores `{t}` and any tokens following") });
        }
        if attrs.is_empty() {
            return Ok(vec![Stmt::Expr(false, e)]);
        }
        let attrs = self.ast.push_list(attrs);
        let r = self.ast.push_row(AttrsStmt::new(attrs, e, false));
        Ok(vec![Stmt::Attrs(r)])
    }

    /// At a `macro_rules` macro's call that is the rest of the expansion, a `;` after it at most.
    fn rules_call_to_end(&mut self) -> bool {
        self.mac_ahead() && self.look_ahead(|p| {
            let Ok(path) = p.path(true) else { return false };
            if !p.rules_macro(&path).is_some_and(|d| d.builtin == 0) || !p.eat(T::Not) || p.delim_tt().is_err() {
                return false;
            }
            p.kind() == T::Eof || p.kind() == T::Semi && p.nth(1) == T::Eof
        })
    }

    /// rustc_parse parser/stmt.rs: parse_stmt_nonterminal/parse_stmt_without_recovery:
    /// leave a let/expression's trailing `;`; a lone `;` is StmtKind::Empty.
    pub fn stmt_fragment(&mut self) -> PResult<()> {
        let attrs = self.outer_attrs()?;
        if self.eat(T::Semi) {
            if !attrs.is_empty() { return self.err("attributes without statement"); }
            return Ok(());
        }
        if self.kind() == T::KwLet {
            self.pos += 1;
            self.pat_top()?;
            if self.eat(T::Colon) {
                self.ty()?;
            }
            if self.eat(T::Eq) {
                self.expr()?;
                if self.eat(T::KwElse) {
                    self.block()?;
                }
            }
            return Ok(());
        }
        if self.at_item_start() {
            self.item(attrs)?;
            self.extra_items.clear();
            return Ok(());
        }
        if self.frags_at(self.tok().lo) & PATH_START != 0 && self.mac_ahead() {
            let lo = self.lo();
            let path = self.path(true)?;
            self.expect(T::Not)?;
            let (delim, toks) = self.delim_tt()?;
            let args = self.mac_args(&path, toks);
            let m = self.ast.push_row(MacCall { path, delim, toks, args });
            let e = self.mk_expr(ExprKind::Mac(m), lo);
            if delim != b'{' || matches!(self.kind(), T::Dot | T::Question) {
                let e = self.postfix(e, lo)?;
                self.expr_continue(e, 0, 0, lo)?;
            }
            return Ok(());
        }
        self.expr().map(|_| ())
    }

    /// A `$i:item` fragment.
    pub fn item_fragment(&mut self) -> PResult<()> {
        let attrs = self.outer_attrs()?;
        let r = self.item(attrs)?;
        // a fragment match only checks the syntax: drop what it generated
        self.extra_items.clear();
        match r {
            Some(_) => Ok(()),
            None => self.err("expected item"),
        }
    }

    /// A `$m:meta` fragment: path, then `(..)` or `= expr` optionally.
    pub fn meta_fragment(&mut self) -> PResult<()> {
        // an expression-style path: `doc(..)` is the meta's arguments, not `Fn(..)` sugar
        self.path(true)?;
        if matches!(self.kind(), T::OpenParen | T::OpenBracket | T::OpenBrace) {
            self.delim_tt()?;
        } else if self.eat(T::Eq) {
            self.expr()?;
        }
        Ok(())
    }

    fn items_until(&mut self, end: T) -> PResult<Vec<ItemId>> {
        let mut items = Vec::new();
        loop {
            if self.kind() == end {
                if end == T::Eof && self.doc_before() {
                    return self.err("expected item after doc comment");
                }
                break;
            }
            if self.kind() == T::Semi {
                // `m! { .. };` : a macro item in braces may be followed by its `;`
                let after_mac = items.last().map_or(false, |id: &ItemId| matches!(self.ast.item(*id).kind, ItemKind::Mac(_) | ItemKind::MacroRules(_)))
                    && self.pos > 0 && self.toks.kind_at(self.pos - 1) == T::CloseBrace;
                // (generated text -- derive output -- is not held to the syntax of written code)
                if !after_mac && (self.tok().lo as usize) < self.src.len() {
                    return self.err("expected item, found `;`");
                }
                self.pos += 1;
                continue;
            }
            let item_tok = self.pos;
            let pend0 = self.pending_shape.len();
            let mut attrs = self.outer_attrs()?;
            if self.kind() == end && !attrs.is_empty() {
                // trailing attrs (e.g. cfg'd out tail) are not valid Rust; be strict
                return self.err("attributes without item");
            }
            // an item whose #[cfg] is false is removed before anything expands in it (rustc
            // cfg-strips before macro expansion: rustc_expand config.rs), but it is parsed first
            // (rustc parses the whole file: a syntax error in a cfg'd-out item is an error). It is
            // parsed with no expansion, derives or macro definitions, and then dropped.
            if !attrs.is_empty() && !self.cfg_active(&attrs) {
                self.parse_cfg_out(attrs)?;
                self.pending_shape.truncate(pend0);
                continue;
            }
            if !self.pending_shape.is_empty() { self.check_pending_attrs()?; }
            if !attrs.is_empty() && self.mac_ahead() { self.record_mac_call_attrs(&attrs); }
            if let Some(v) = self.try_expand_rules(|p, _, _| p.items_until(T::Eof))? {
                items.extend(v);
                continue;
            }
            // an attribute macro (`#[proc_macro_attribute]` of the graph) replaces the item with
            // its output: the item is parsed for its extent only (no expansion), then dropped
            if !attrs.is_empty() && self.macros.is_some() && self.cfg_out == 0 {
                let mut hints = Vec::new();
                if let Some((k, entry)) = crate::builtins::attr_macro_at(self, &attrs, &mut hints) {
                    let head = self.pos;
                    self.parse_cfg_out(attrs.clone())?;
                    let x = crate::builtins::expand_attr_macro(self, &attrs, k, &entry, item_tok, head, self.pos).map_err(|(pos, msg)| PErr { pos, msg })?;
                    self.append_origins(&x, self.toks.lo_at(item_tok));
                    let start = self.expand_toks(&x.text, &x.toks, self.toks.lo_at(item_tok));
                    let v = self.in_expansion(start, |p| p.items_until(T::Eof))?;
                    items.extend(v);
                    continue;
                }
                crate::item_hints::mark(self, &mut attrs, &hints)?;
            }
            // an expansion's items end at a `stmt` fragment, which is no item (rustc
            // parse_ast_fragment: parse_item gives None, then ensure_complete_parse)
            if end == T::Eof && self.exp_depth > 0 && attrs.is_empty() && self.at_stmt_frag() {
                return Err(PErr { pos: self.lo(), msg: "macro expansion ignores `stmt` metavariable and any tokens following".into() });
            }
            self.normalize_builtin_test_attrs(&mut attrs);
            let dattrs = if attrs.is_empty() || self.macros.is_none() { Vec::new() } else { attrs.clone() };
            match self.item(attrs)? {
                Some(id) => {
                    items.push(id);
                    if self.in_assoc == 0 {
                        items.append(&mut self.extra_items);
                    } else { items.append(&mut self.extra_assoc_items); }
                }
                None => return self.err("expected item"),
            }
            items.extend(self.hosted_derives(&dattrs, item_tok)?);
        }
        Ok(items)
    }

    /// Expand derives for module and block items alike, before item/impl collection.
    /// The proc-macro host selects native or JIT execution.
    fn hosted_derives(&mut self, attrs: &[Attr], item_tok: usize) -> PResult<Vec<ItemId>> {
        if attrs.is_empty() || self.macros.is_none() || self.cfg_out != 0 {
            return Ok(Vec::new());
        }
        let r = crate::builtins::derive_items(self, attrs, item_tok, self.pos).map_err(|(pos, msg)| PErr { pos, msg })?;
        let Some(x) = r else { return Ok(Vec::new()) };
        let _profile = crate::load_profile::span(self.session.runtime.profile, "derive-output-parse", self.bctx.as_ref().map_or("", |c| c.path.as_str()));
        let tp = std::time::Instant::now();
        let origins_profile = crate::load_profile::span(self.session.runtime.profile, "derive-output-origins", self.bctx.as_ref().map_or("", |c| c.path.as_str()));
        self.append_origins(&x, self.toks.lo_at(item_tok));
        let start = self.expand_toks(&x.text, &x.toks, self.toks.lo_at(item_tok));
        drop(origins_profile);
        // Pending built-in derive impls belong to the caller's item list, not to any
        // module or associated-item list introduced by the hosted expansion.
        let outer_items = std::mem::take(&mut self.extra_items);
        let items = self.in_expansion(start, |p| p.items_until(T::Eof));
        self.extra_items = outer_items;
        crate::macro_reg::add_stats(0, tp.elapsed().as_nanos() as u64, 0);
        items
    }

    /// Do the item's `#[cfg]`s hold for this file's crate? (No file context: yes.)
    fn cfg_active(&self, attrs: &[Attr]) -> bool {
        let Some(ctx) = &self.bctx else { return true };
        if !attrs.iter().any(|a| a.toks.hi > a.toks.lo && self.tok_text(self.toks.at(a.toks.lo as usize)) == b"cfg") {
            return true;
        }
        let view = lazy_bodies::TokView::new(self.src, &self.toks, &self.ext);
        let p = view.src();
        crate::cfg::active(p, attrs, &ctx.cfg)
    }

    /// A cfg'd-out item: parsed for its syntax only (no macro expansion, no derives, no
    /// macro_rules definitions, no generated items), then removed from the tree.
    fn parse_cfg_out(&mut self, attrs: Vec<Attr>) -> PResult<()> {
        match self.parse_stripped(|p| p.item(attrs))? {
            Some(_) => Ok(()),
            None => self.err("expected item"),
        }
    }

    /// Where a cfg-stripped construct that starts at the current token begins: the attributes and
    /// doc comments right before it (`#[..]`, `#![..]`) go with it.
    fn stripped_from(&self) -> u32 {
        if self.lit_errs.is_empty() {
            return 0;
        }
        let mut i = self.pos;
        loop {
            if i > 0 && self.toks.kind_at(i - 1) == T::DocComment {
                i -= 1;
                continue;
            }
            if i > 0 && self.toks.kind_at(i - 1) == T::CloseBracket {
                let mut depth = 0i32;
                let mut j = i - 1;
                let open = loop {
                    match self.toks.kind_at(j) {
                        T::CloseParen | T::CloseBracket | T::CloseBrace => depth += 1,
                        T::OpenParen | T::OpenBracket | T::OpenBrace => depth -= 1,
                        _ => {}
                    }
                    if depth == 0 { break Some(j); }
                    if j == 0 { break None; }
                    j -= 1;
                };
                if let Some(j) = open {
                    if j >= 1 && self.toks.kind_at(j - 1) == T::Pound {
                        i = j - 1;
                        continue;
                    }
                    if j >= 2 && self.toks.kind_at(j - 1) == T::Not && self.toks.kind_at(j - 2) == T::Pound {
                        i = j - 2;
                        continue;
                    }
                }
            }
            return self.toks.lo_at(i);
        }
    }

    /// A cfg-stripped construct, from `from` to the current token, is never lowered: rustc reports
    /// none of its literals' suffix or size errors (lit_errs; `#[cfg(any())] compile_error!("a "b"
    /// c")` holds the string `"a "b` with the suffix `b`, relax issue 125).
    fn lift_lit_errs(&mut self, from: u32) {
        if self.lit_errs.is_empty() {
            return;
        }
        let to = self.lo();
        self.lit_errs.retain(|e| e.0 < from || e.0 >= to);
    }

    /// Whether a literal error of lit_errs stands in [lo, hi).
    fn lit_err_in(&self, lo: u32, hi: u32) -> bool {
        let k = self.lit_errs.partition_point(|e| e.0 < lo);
        self.lit_errs.get(k).is_some_and(|e| e.0 < hi)
    }

    fn with_cfg_active<R>(&mut self, active: bool, pend0: usize, f: impl FnOnce(&mut Self) -> PResult<R>) -> PResult<R> {
        if active {
            return f(self);
        }
        let from = self.stripped_from();
        let macros = self.macros.take();
        self.cfg_out += 1;
        let r = f(self);
        self.cfg_out -= 1;
        self.lift_lit_errs(from);
        self.macros = macros;
        self.pending_shape.truncate(pend0);
        r
    }

    /// Runs `parse` as a cfg-stripped construct: no macro expansion, and everything it adds
    /// to the tree is removed again.
    fn parse_stripped<R>(&mut self, parse: impl FnOnce(&mut Self) -> PResult<R>) -> PResult<R> {
        let extra_items = self.extra_items.len();
        let ends = self.ast.ends();
        let from = self.stripped_from();
        let macros = self.macros.take();
        self.cfg_out += 1;
        let r = parse(self);
        self.cfg_out -= 1;
        self.lift_lit_errs(from);
        self.macros = macros;
        let base = self.ast.bases();
        let len = |i: usize| (ends[i] - base[i]) as usize;
        self.ast.exprs.truncate(len(0));
        self.ast.pats.truncate(len(1));
        self.ast.tys.truncate(len(2));
        self.ast.items.truncate(len(23));
        self.ast.blocks.truncate(len(3));
        self.ast.fn_sigs.truncate(len(24));
        if let Some(c) = self.ast.cold_mut_if_present() {
            c.mac_args.truncate(len(4));
            c.expr_hi_overflow.truncate(len(56));
            c.tuple_struct_pats.truncate(len(53));
            c.struct_pats.truncate(len(54));
            c.block_attrs.truncate(len(52));
            c.params.truncate(len(25));
            c.field_defs.truncate(len(26));
            c.variants.truncate(len(27));
            c.use_trees.truncate(len(28));
            c.item_lists.truncate(len(29));
            c.where_preds.truncate(len(30));
            c.method_calls.truncate(len(31));
            c.for_exprs.truncate(len(32));
            c.closure_exprs.truncate(len(33));
            c.struct_exprs.truncate(len(34));
            c.mac_calls.truncate(len(35));
            c.while_exprs.truncate(len(36));
            c.use_items.truncate(len(39));
            c.struct_items.truncate(len(40));
            c.union_items.truncate(len(41));
            c.enum_items.truncate(len(42));
            c.alias_items.truncate(len(43));
            c.trait_items.truncate(len(44));
            c.trait_alias_items.truncate(len(45));
            c.impl_items.truncate(len(46));
            c.foreign_mods.truncate(len(47));
            c.vis_paths.truncate(len(48));
        }
        // path_seg_overflow stays with the retained path_segs.
        // let_stmts / attrs_stmts stay: the statement lists (never truncated here) keep the
        // cfg'd-out bodies' statements, which point at them
        self.extra_items.truncate(extra_items);
        r
    }

    // ------------------------------------------------------------ visibility

    fn vis(&mut self) -> PResult<Vis> {
        if self.kind() == T::KwCrate && self.nth(1) != T::PathSep {
            // `crate` visibility (old nightly); treat as pub
            if matches!(self.nth(1), T::KwFn | T::KwStruct | T::KwEnum | T::KwMod | T::KwUse) {
                self.pos += 1;
                return Ok(Vis::CRATE);
            }
        }
        if !self.eat(T::KwPub) {
            return Ok(Vis::PRIVATE);
        }
        if self.kind() == T::OpenParen {
            match (self.nth(1), self.nth(2)) {
                (T::KwCrate, T::CloseParen) => {
                    self.pos += 3;
                    return Ok(Vis::CRATE);
                }
                (T::KwSuper, T::CloseParen) => {
                    self.pos += 3;
                    return Ok(Vis::SUPER);
                }
                (T::KwSelfValue, T::CloseParen) => {
                    self.pos += 3;
                    return Ok(Vis::SELF_MOD);
                }
                (T::KwIn, _) => {
                    self.pos += 2;
                    let p = self.path(false)?;
                    self.expect(T::CloseParen)?;
                    return Ok(Vis::in_path(self.ast.push_row(p)));
                }
                _ => {}
            }
        }
        Ok(Vis::PUB)
    }

    // ------------------------------------------------------------ items

    /// Is the current token the start of an item (used in statement position)?
    fn at_item_start(&self) -> bool {
        match self.kind() {
            T::KwPub | T::KwFn | T::KwStruct | T::KwEnum | T::KwTrait | T::KwType | T::KwMod | T::KwUse
            | T::KwImpl => true,
            T::KwExtern => true,
            T::KwStatic => matches!(self.nth(1), T::Ident | T::RawIdent | T::KwMut),
            T::KwConst => match self.nth(1) {
                T::Ident | T::RawIdent => self.nth(2) == T::Colon,
                T::KwFn | T::KwUnsafe | T::KwAsync | T::KwExtern => true,
                _ => false,
            },
            T::KwUnsafe => matches!(self.nth(1), T::KwFn | T::KwImpl | T::KwTrait | T::KwExtern)
                || self.is_word(1, b"auto"),
            T::KwAsync => matches!(self.nth(1), T::KwFn | T::KwUnsafe),
            T::Ident => {
                (self.is_word(0, b"union") && matches!(self.nth(1), T::Ident | T::RawIdent))
                    || (self.is_word(0, b"macro_rules") && self.nth(1) == T::Not)
                    || (self.is_word(0, b"macro") && matches!(self.nth(1), T::Ident | T::RawIdent))
                    || (self.is_word(0, b"auto") && self.nth(1) == T::KwTrait)
            }
            _ => false,
        }
    }

    /// Code generation reads linkage attributes from the published tree, so keep the
    /// expanded string, not the name of the macro which produced it.
    fn expand_linkage_attrs(&mut self, attrs: &mut [Attr]) -> PResult<()> {
        if self.cfg_out != 0 || self.macros.is_none() || !self.cfg_active(attrs) { return Ok(()); }
        for attr in attrs {
            let meta = attr.meta_tokens(|i| self.toks.kind_at(i as usize));
            let (lo, hi) = (meta.lo as usize, meta.hi as usize);
            if hi <= lo + 3 || self.toks.kind_at(lo + 1) != T::Eq { continue; }
            let name = String::from_utf8_lossy(self.tok_text(self.toks.at(lo))).into_owned();
            if !matches!(name.as_str(), "link_name" | "export_name" | "link_section") { continue; }
            let written = TokRange { lo: (lo + 2) as u32, hi: hi as u32 };
            let value = self.eager_macro_arg(written)?;
            if value == written { continue; }
            let (text, string) = crate::builtins::eval_lit_range(self, value.lo as usize, value.hi as usize)
                .map_err(|msg| PErr { pos: self.toks.lo_at(lo), msg })?;
            if !string { return Err(PErr { pos: self.toks.lo_at(lo), msg: format!("`{name}` requires a string literal") }); }
            let mut w = TokText::default();
            if meta != attr.toks {
                w.word(T::KwUnsafe, "unsafe");
                w.word(T::OpenParen, "(");
            }
            w.word(T::Ident, &name);
            w.word(T::Eq, "=");
            w.word(T::Str, &format!("{text:?}"));
            if meta != attr.toks {
                w.word(T::CloseParen, ")");
            }
            let start = self.expand_toks(&w.s, &w.toks, self.toks.lo_at(attr.toks.lo as usize));
            attr.toks = TokRange { lo: start as u32, hi: (self.toks.len() - 1) as u32 };
        }
        Ok(())
    }

    /// An item, also one inside a fn body: its own text is not the body's (an impl or a const in
    /// a hole body is seen by other crates), so it is no hole until a fn of its own says so.
    fn item(&mut self, attrs: Vec<Attr>) -> PResult<Option<ItemId>> {
        if self.at_stmt_frag() { return self.stmt_frag_err("item"); }
        let outer = std::mem::replace(&mut self.hole_body, false);
        let r = self.item_here(attrs);
        self.hole_body = outer;
        r
    }

    fn item_here(&mut self, mut attrs: Vec<Attr>) -> PResult<Option<ItemId>> {
        self.expand_linkage_attrs(&mut attrs)?;
        // rustc_passes check_attr `check_doc_inline`: `doc(inline)` and `doc(no_inline)` on one item conflict
        if self.cfg_out == 0 && attrs.len() > 1 {
            let (mut inline, mut no_inline) = (false, false);
            for a in &attrs {
                let (lo, hi) = (a.toks.lo as usize, a.toks.hi as usize);
                if hi <= lo + 1 || (self.toks.lo_at(lo) as usize) >= self.src.len() || self.tok_text(self.toks.at(lo)) != b"doc" { continue; }
                for k in lo + 1..hi {
                    match self.tok_text(self.toks.at(k)) {
                        b"inline" => inline = true,
                        b"no_inline" => no_inline = true,
                        _ => {}
                    }
                }
            }
            if inline && no_inline {
                return self.err("conflicting doc inlining attributes");
            }
        }
        let lo = self.lo();
        let tok_lo = self.pos;
        self.scratch.0.item_start.push([self.ast.exprs.len() as u32, self.ast.pats.len() as u32]);
        let r = self.item_inner(attrs, lo);
        self.item_start.pop();
        if let Ok(Some(id)) = &r {
            if !self.ast.item(*id).attrs.is_empty() {
                self.derive_after(*id, tok_lo)?;
            }
            if self.cfg_out == 0 && matches!(self.ast.item(*id).kind, ItemKind::Struct(..) | ItemKind::Enum(..)) {
                self.default_consts(*id, tok_lo)?;
            }
        }
        r
    }

    fn item_inner(&mut self, attrs: Vec<Attr>, lo: u32) -> PResult<Option<ItemId>> {
        let vis = self.vis()?;
        let mut name = Ident::default();
        // `default` (specialization) in impls
        let mut default_ = false;
        if self.is_word(0, b"default")
            && matches!(self.nth(1), T::KwFn | T::KwUnsafe | T::KwConst | T::KwType | T::KwImpl | T::KwAsync | T::KwExtern | T::KwPub)
        {
            self.pos += 1;
            default_ = true;
        }
        // `safe static X: T;` in an `unsafe extern` block (`safe fn` is below)
        if self.foreign_abi.is_some() && self.is_word(0, b"safe") && self.nth(1) == T::KwStatic {
            self.pos += 1;
        }
        let kind = match self.kind() {
            T::KwUse => {
                let use_lo = self.lo();
                self.pos += 1;
                let global = self.eat(T::PathSep) || self.at_dollar_crate();
                let tree = self.use_tree()?;
                self.expect(T::Semi)?;
                // imports a macro expansion wrote, and those of a file the prescan did not read
                // (the file's own are in the prescan's tree otherwise)
                if self.macros.is_some() && (use_lo as usize >= self.src.len() || !self.file_prescanned()) {
                    self.record_use(global, &tree, self.use_vis(vis));
                }
                ItemKind::Use(self.ast.push_row(UseItem { global, tree }))
            }
            T::KwExtern if self.nth(1) == T::KwCrate => {
                let extern_lo = self.lo();
                self.pos += 2;
                let self_crate = self.eat(T::KwSelfValue);
                name = if self_crate {
                    Ident { lo: self.prev_hi() - 4, hi: self.prev_hi() }
                } else {
                    self.ident_tok()?
                };
                let rename = if self.eat(T::KwAs) { Some(self.ident_or_underscore()?) } else { None };
                self.expect(T::Semi)?;
                // an `extern crate dep as alias;` a macro expansion wrote binds `alias` for the
                // macro paths that follow it (serde_derive: `extern crate serde as _serde;
                // _serde::__require_serde_not_serde_core!();`); the file's own are in the
                // prescan's tree, as with `use`
                if let Some(m) = self.macros.as_ref().filter(|_| extern_lo as usize >= self.src.len() && !self_crate) {
                    let crate_name = String::from_utf8_lossy(self.bytes(name.lo, name.hi)).trim_start_matches("r#").to_string();
                    let bind = rename.map_or(crate_name.clone(), |r| String::from_utf8_lossy(self.bytes(r.lo, r.hi)).trim_start_matches("r#").to_string());
                    if bind != "_" {
                        m.add_use(&self.cur_module(), bind, vec![String::new(), crate_name], self.use_vis(vis));
                    }
                }
                ItemKind::ExternCrate(OptIdent::from(rename))
            }
            T::KwExtern if matches!(self.nth(1), T::OpenBrace) || (self.nth(2) == T::OpenBrace && is_str(self.nth(1))) => {
                self.pos += 1;
                let abi = self.abi()?;
                let items = self.foreign_items(abi)?;
                ItemKind::ForeignMod(self.ast.push_row(ForeignModItem { abi: OptIdent::from(abi), items, unsafe_: 0 }))
            }
            T::KwUnsafe if self.nth(1) == T::KwExtern && (self.nth(2) == T::OpenBrace || (is_str(self.nth(2)) && self.nth(3) == T::OpenBrace)) => {
                self.pos += 2;
                let abi = self.abi()?;
                let items = self.foreign_items(abi)?;
                ItemKind::ForeignMod(self.ast.push_row(ForeignModItem { abi: OptIdent::from(abi), items, unsafe_: 1 }))
            }
            T::KwFn | T::KwConst | T::KwAsync | T::KwUnsafe | T::KwExtern
                if self.fn_ahead() =>
            {
                // rustc's builtin test expansion removes this function in normal
                // builds before expanding macros in its signature or body.
                let (n, mut sig, body) = self.with_cfg_active(self.test_fn_active(&attrs), self.pending_shape.len(), |p| p.fn_item())?;
                if let Some(abi) = self.foreign_abi {
                    sig.abi = OptAbi::from(Some(abi));
                    sig.unsafe_ = true;
                }
                name = n;
                ItemKind::Fn(self.ast.push_fn_sig(sig), OptBlockId::from(body), default_)
            }
            T::Ident if (self.is_word(0, b"safe")) && self.fn_ahead_from(1) => {
                self.pos += 1;
                let (n, mut sig, body) = self.with_cfg_active(self.test_fn_active(&attrs), self.pending_shape.len(), |p| p.fn_item())?;
                if let Some(abi) = self.foreign_abi { sig.abi = OptAbi::from(Some(abi)); }
                name = n;
                ItemKind::Fn(self.ast.push_fn_sig(sig), OptBlockId::from(body), default_)
            }
            T::KwStruct => {
                self.pos += 1;
                name = self.ident_tok()?;
                let mut g = self.generics()?;
                let data = if self.kind() == T::OpenParen {
                    let f = self.tuple_fields()?;
                    self.where_clause(&mut g)?;
                    self.expect(T::Semi)?;
                    VariantData::Tuple(f)
                } else {
                    self.where_clause(&mut g)?;
                    if self.eat(T::Semi) {
                        VariantData::Unit
                    } else {
                        VariantData::Struct(self.named_fields()?)
                    }
                };
                ItemKind::Struct(self.ast.push_row(StructItem { generics: g, data }))
            }
            T::Ident if self.is_word(0, b"union") && matches!(self.nth(1), T::Ident | T::RawIdent) => {
                self.pos += 1;
                name = self.ident_tok()?;
                let mut g = self.generics()?;
                self.where_clause(&mut g)?;
                let fields = self.named_fields()?;
                ItemKind::Union(self.ast.push_row(UnionItem { generics: g, fields }))
            }
            T::KwEnum => {
                self.pos += 1;
                name = self.ident_tok()?;
                let mut g = self.generics()?;
                self.where_clause(&mut g)?;
                self.expect(T::OpenBrace)?;
                let mut vars = Vec::new();
                while self.kind() != T::CloseBrace {
                    let attrs = self.outer_attrs()?;
                    let _ = self.vis()?;
                    let vname = self.ident_tok()?;
                    // a `$t:ty` fragment cannot start the fields of a variant (rustc: a `ty` metavariable)
                    if self.frags_at(self.tok().lo) & TY_START != 0 && self.cfg_out == 0 {
                        return self.err("expected one of `(`, `,`, `=`, `{`, or `}`, found `ty` metavariable");
                    }
                    let data = match self.kind() {
                        T::OpenParen => VariantData::Tuple(self.tuple_fields()?),
                        T::OpenBrace => VariantData::Struct(self.named_fields()?),
                        _ => VariantData::Unit,
                    };
                    let disc = if self.eat(T::Eq) { Some(self.expr()?) } else { None };
                    vars.push(Variant { attrs: self.ast.push_list(attrs), name: vname, data, disc: OptExprId::from(disc) });
                    if !self.eat(T::Comma) {
                        break;
                    }
                }
                self.expect(T::CloseBrace)?;
                let variants = self.ast.push_list(vars);
                ItemKind::Enum(self.ast.push_row(EnumItem { generics: g, variants }))
            }
            T::KwTrait => {
                self.pos += 1;
                self.trait_item(&mut name, false, false)?
            }
            T::KwUnsafe if self.nth(1) == T::KwTrait => {
                self.pos += 2;
                self.trait_item(&mut name, true, false)?
            }
            T::Ident if self.is_word(0, b"auto") && self.nth(1) == T::KwTrait => {
                self.pos += 2;
                self.trait_item(&mut name, false, true)?
            }
            T::KwUnsafe if self.is_word(1, b"auto") => {
                self.pos += 3;
                self.trait_item(&mut name, true, true)?
            }
            T::KwImpl => {
                self.pos += 1;
                self.impl_item(false, default_)?
            }
            T::KwUnsafe if self.nth(1) == T::KwImpl => {
                self.pos += 2;
                self.impl_item(true, default_)?
            }
            T::KwType => {
                self.pos += 1;
                name = self.ident_tok()?;
                let mut generics = self.generics()?;
                let bounds = if self.eat(T::Colon) { self.bounds()? } else { List::EMPTY };
                self.where_clause(&mut generics)?;
                let ty = if self.eat(T::Eq) { Some(self.ty_plus()?) } else { None };
                // (a free alias takes its where clause before the `=`; only associated types may put it after)
                if ty.is_some() && self.in_assoc == 0 && self.foreign_abi.is_none() && self.kind() == T::KwWhere {
                    return self.err("where clauses are not allowed after the type for type aliases");
                }
                self.where_clause(&mut generics)?;
                self.expect(T::Semi)?;
                ItemKind::TypeAlias(self.ast.push_row(TypeAliasItem { generics, bounds, ty: OptTyId::from(ty) }))
            }
            T::KwConst => {
                self.pos += 1;
                name = self.ident_or_underscore()?;
                // generic consts (unstable) not supported
                let ty = if self.eat(T::Colon) { Some(self.ty()?) } else { None };
                let e = if self.eat(T::Eq) { Some(self.expr()?) } else { None };
                self.expect(T::Semi)?;
                ItemKind::Const(OptTyId::from(ty), OptExprId::from(e))
            }
            T::KwStatic => {
                self.pos += 1;
                let m = self.eat(T::KwMut);
                name = self.ident_tok()?;
                self.expect(T::Colon)?;
                let ty = self.ty()?;
                let e = if self.eat(T::Eq) { Some(self.expr()?) } else { None };
                self.expect(T::Semi)?;
                ItemKind::Static(m, ty, OptExprId::from(e))
            }
            T::KwMod => {
                self.pos += 1;
                name = self.ident_tok()?;
                if self.eat(T::Semi) {
                    ItemKind::Mod(Opt::None)
                } else {
                    self.expect(T::OpenBrace)?;
                    let mut inner = Vec::new();
                    self.inner_attrs(&mut inner)?;
                    let active = self.cfg_active(&inner);
                    let from = self.stripped_from();
                    let macros = if !active {
                        self.cfg_out += 1;
                        self.macros.take()
                    } else {
                        None
                    };
                    let mname = String::from_utf8_lossy(self.bytes(name.lo, name.hi)).trim_start_matches("r#").to_string();
                    self.mod_stack.push(mname);
                    let scope_depth = self.scope_stack.len();
                    let scope = self.push_rules_scope();
                    let no_prelude = attrs.iter().chain(inner.iter()).any(|a| a.toks.hi > a.toks.lo && self.tok_text(self.toks.at(a.toks.lo as usize)) == b"no_implicit_prelude");
                    if no_prelude { self.no_prelude += 1; }
                    let items = self.items_until(T::CloseBrace);
                    if no_prelude { self.no_prelude -= 1; }
                    self.scope_stack.truncate(scope_depth);
                    // `#[macro_use]` on the module: its macros stay in scope after it
                    let escape = attrs.iter().chain(inner.iter()).any(|a| a.toks.hi > a.toks.lo && self.tok_text(self.toks.at(a.toks.lo as usize)) == b"macro_use");
                    if escape {
                        let outer = self.scope_stack.last().copied().unwrap_or(0);
                        for r in self.rule_scopes.iter_mut().filter(|r| r.1 == scope) { r.1 = outer; }
                    }
                    self.mod_stack.pop();
                    if !active {
                        self.cfg_out -= 1;
                        self.lift_lit_errs(from);
                        self.macros = macros;
                    }
                    let items = items?;
                    self.expect(T::CloseBrace)?;
                    let mut attrs = attrs;
                    attrs.extend(inner);
                    let attrs = self.ast.push_list(attrs);
                    let items = self.ast.push_list(items);
                    return Ok(Some(self.push_item(Item::new(default_, [0; 4], attrs, vis, name, ItemKind::Mod(Opt::Some(items)), lo, self.prev_hi()))));
                }
            }
            T::Ident if self.is_word(0, b"macro_rules") && self.nth(1) == T::Not => {
                if !vis.is_private() {
                    return Err(PErr { pos: self.tok().lo, msg: "can't qualify macro_rules invocation with `pub`".into() });
                }
                let definition = self.tok().lo;
                self.pos += 2;
                name = self.ident_tok()?;
                let (d, toks) = self.delim_tt()?;
                if toks.hi <= toks.lo {
                    return Err(PErr { pos: self.toks.lo_at(toks.lo as usize), msg: "macros must contain at least one rule".into() });
                }
                if d != b'{' {
                    self.eat(T::Semi);
                }
                let exported = attrs.iter().any(|a| a.toks.hi > a.toks.lo && self.tok_text(self.toks.at(a.toks.lo as usize)) == b"macro_export");
                let local_inner = attrs.iter().any(|a| a.toks.hi > a.toks.lo && self.tok_text(self.toks.at(a.toks.lo as usize)) == b"macro_export" && (a.toks.lo..a.toks.hi).any(|k| self.tok_text(self.toks.at(k as usize)) == b"local_inner_macros"));
                self.define_rules(definition, name, toks, exported, local_inner)?;
                ItemKind::MacroRules(toks)
            }
            // rustc_parse `parse_item_decl_macro`: `macro name(args) { body }` or
            // `macro name { rules }`. Macros 2.0 are unstable (decl_macro): the syntax parses
            // and only a cfg-stripped item is accepted.
            T::Ident if self.is_word(0, b"macro") && matches!(self.nth(1), T::Ident | T::RawIdent) && self.cfg_out > 0 => {
                self.pos += 1;
                name = self.ident_tok()?;
                if self.kind() == T::OpenParen {
                    self.delim_tt()?;
                }
                let (_, toks) = self.delim_tt()?;
                ItemKind::MacroRules(toks)
            }
            T::Ident | T::PathSep | T::KwSelfValue | T::KwSuper | T::KwCrate
                if self.mac_ahead() =>
            {
                let path_lo = self.lo();
                let path = self.path(true)?;
                self.expect(T::Not)?;
                if !vis.is_private() {
                    return Err(PErr { pos: path_lo, msg: "can't qualify macro invocation with `pub`".into() });
                }
                // `name! ident { }` (macro 2.0 style) not supported
                // rustc_expand: an expression macro of the std prelude does not expand to items
                if self.macros.is_some() && self.cfg_out == 0 && (path_lo as usize) < self.src.len() && self.no_item_macro(&path) {
                    return Err(PErr { pos: path_lo, msg: "expected one of `!` or `::`, found `(`: this macro does not expand to items".into() });
                }
                let (delim, toks) = self.delim_tt()?;
                if delim != b'{' {
                    self.eat(T::Semi);
                }
                let args = self.mac_args(&path, toks);
                ItemKind::Mac(self.ast.push_row(MacCall { path, delim, toks, args }))
            }
            _ => {
                if vis.is_private() && attrs.is_empty() && !default_ {
                    return Ok(None);
                }
                return self.err("expected item after attributes/visibility");
            }
        };
        let hi = self.prev_hi();
        let mut attrs = attrs;
        attrs.extend(std::mem::take(&mut self.pending_inner));
        let attrs = self.ast.push_list(attrs);
        Ok(Some(self.push_item(Item::new(default_, [0; 4], attrs, vis, name, kind, lo, hi))))
    }

    fn push_item(&mut self, mut it: Item) -> ItemId {
        let st = self.item_start[self.item_start.len() - 1];
        it.ranges = [st[0], self.ast.exprs.len() as u32, st[1], self.ast.pats.len() as u32];
        self.ast.items.push(it);
        ItemId(self.ast.base_of(23) + self.ast.items.len() as u32 - 1)
    }

    fn ident_or_underscore(&mut self) -> PResult<Ident> {
        let t = self.tok();
        if t.kind == T::Ident && self.tok_text(t) == b"_" {
            self.pos += 1;
            return Ok(Ident { lo: t.lo, hi: t.hi });
        }
        self.ident_tok()
    }

    /// The optional ABI string literal after `extern` (rustc_parse `parse_abi`: a string literal
    /// without a suffix).
    fn abi(&mut self) -> PResult<Option<Ident>> {
        if !is_str(self.kind()) {
            return Ok(None);
        }
        let t = self.bump();
        let text = self.bytes(t.lo, t.hi);
        let hashes = if t.kind == T::RawStr { text[1..].iter().take_while(|&&c| c == b'#').count() } else { 0 };
        let closed = text.len() > hashes && text[text.len() - hashes..].iter().all(|&c| c == b'#') && text[text.len() - hashes - 1] == b'"';
        if !closed {
            return Err(PErr { pos: t.lo, msg: "suffixes on string literals are invalid".to_string() });
        }
        Ok(Some(Ident { lo: t.lo, hi: t.hi }))
    }

    /// path `!` delimiter (item- or statement-level macro call)
    fn mac_ahead(&self) -> bool {
        let mut i = self.pos;
        if self.toks.kind_at(i) == T::PathSep {
            i += 1;
        }
        loop {
            match self.toks.kind_at(i) {
                T::Ident | T::RawIdent | T::KwSelfValue | T::KwSuper | T::KwCrate => i += 1,
                _ => return false,
            }
            match self.toks.kind_at(i) {
                T::PathSep => i += 1,
                T::Not => {
                    return matches!(self.toks.kind_at(i + 1), T::OpenParen | T::OpenBracket | T::OpenBrace);
                }
                _ => return false,
            }
        }
    }

    fn fn_ahead(&self) -> bool {
        self.fn_ahead_from(0)
    }
    fn fn_ahead_from(&self, mut n: usize) -> bool {
        loop {
            match self.nth(n) {
                T::KwFn => return true,
                T::KwConst | T::KwAsync | T::KwUnsafe => n += 1,
                T::KwExtern => {
                    n += 1;
                    if is_str(self.nth(n)) {
                        n += 1;
                    }
                }
                T::Ident if self.is_word(n, b"safe") => n += 1,
                _ => return false,
            }
        }
    }

    fn fn_item(&mut self) -> PResult<(Ident, FnSig, Option<BlockId>)> {
        let mut konst = false;
        let mut asyncness = false;
        let mut unsafe_ = false;
        let mut abi = None;
        // rustc parse_fn_front_matter: `const`? `async`? (`unsafe` | `safe`)? (`extern` ABI?)? `fn`,
        // in that order; `stage` is the last qualifier read (1 const, 2 async, 3 safety, 4 extern)
        let mut stage = 0;
        loop {
            let this = match self.kind() {
                T::KwConst => 1,
                T::KwAsync => 2,
                T::KwUnsafe => 3,
                T::Ident if self.is_word(0, b"safe") => 3,
                T::KwExtern => 4,
                T::KwFn => break,
                _ => return self.err("expected fn"),
            };
            if this <= stage {
                let found = match this { 1 => "const", 2 => "async", 3 => if self.kind() == T::KwUnsafe { "unsafe" } else { "safe" }, _ => "extern" };
                let expected: &str = match stage {
                    1 => "one of `async`, `extern`, `fn`, `safe`, or `unsafe`",
                    2 => "one of `extern`, `fn`, `safe`, or `unsafe`",
                    3 => "one of `extern` or `fn`",
                    _ => "`fn`",
                };
                return self.err(&format!("expected {}, found keyword `{}`", expected, found));
            }
            stage = this;
            match this {
                1 => konst = true,
                2 => asyncness = true,
                3 => if self.kind() == T::KwUnsafe { unsafe_ = true },
                _ => {
                    self.pos += 1;
                    abi = Some(self.abi()?);
                    continue;
                }
            }
            self.pos += 1;
        }
        self.expect(T::KwFn)?;
        let name = self.ident_tok()?;
        let mut generics = self.generics()?;
        let (self_param, params, variadic) = self.fn_params()?;
        let ret_at = self.pos;
        let ret = if self.eat(T::RArrow) { Some(self.ty_noplus_ret()?) } else { None };
        self.where_clause(&mut generics)?;
        // a hole body (no other crate's check sees it): not const, not async, no `impl` from the
        // return arrow to the body (ParsedFile::returns_impl, as cache/items.rs reads it)
        let hole = !konst && !asyncness && !(ret.is_some() && (ret_at..self.pos).any(|i| self.toks.kind_at(i) == T::KwImpl));
        let mut lazy_body = None;
        let body = if self.eat(T::Semi) {
            None
        } else if self.kind() == T::OpenBrace && self.nth(1) == T::LazyBody {
            // a skeleton lex's body (W2.3a): `{`, its bytes as one token, `}`
            let lazy_idx = self.pos + 1;
            if self.cfg_out > 0 {
                // a cfg-stripped fn: rustc lexes and cooks its every token and parses its body
                // (parse_stripped), as the full lex's parse does
                self.check_stripped_lazy_body(lazy_idx)?;
                self.pos += 3;
            } else if self.can_defer_lazy(self.lazy_flag_at(lazy_idx)) {
                self.pos += 3;
                if !self.mod_stack.is_empty() {
                    self.lazy_mods.push((lazy_idx as u32, self.mod_stack.clone()));
                }
                lazy_body = Some(TokRange { lo: lazy_idx as u32, hi: lazy_idx as u32 + 1 });
            } else {
                // (parse_owned_input parses the file again from its full lex)
                self.skeleton_fallback = true;
                return self.err("relax: a skeleton-lexed fn body cannot be deferred here");
            }
            None
        } else if self.lazy_bodies && self.kind() == T::OpenBrace && !self.lit_err_in(self.lo(), u32::MAX) {
            // (with a literal error ahead the bodies parse: a cfg-stripped part of one may hold it)
            let (_, r) = self.delim_tt()?;
            lazy_body = Some(r);
            None
        } else {
            let outline = (self.lazy_auto && self.kind() == T::OpenBrace).then(|| self.body_outline());
            if let Some(BodyOutline::Mismatched(pos)) = outline {
                return Err(PErr { pos, msg: "mismatched closing delimiter".into() });
            }
            if let Some(BodyOutline::Deferred(r)) = outline {
                self.pos = r.hi as usize + 1;
                if !self.mod_stack.is_empty() {
                    self.lazy_mods.push((r.lo, self.mod_stack.clone()));
                }
                lazy_body = Some(r);
                None
            } else {
                let stats = lazy_stats_on() && self.kind() == T::OpenBrace;
                let profile = self.session.runtime.profile;
                let why = if stats || profile {
                    match outline.unwrap_or_else(|| self.body_outline()) {
                        BodyOutline::Eager(why) => why,
                        _ => 0,
                    }
                } else { 0 };
                let phase = match why {
                    0 => "parse-body-skippable",
                    1 => "parse-body-macro-output",
                    2 => "parse-body-items",
                    3 => "parse-body-macro-rules",
                    4 => "parse-body-array-length",
                    5 => "parse-body-fragment",
                    6 => "parse-body-other-macro",
                    8 => "parse-body-literal-error",
                    _ => "parse-body-no-scope",
                };
                let _profile = crate::load_profile::span(profile, phase, self.bctx.as_ref().map_or("", |c| c.path.as_str()));
                let outer = std::mem::replace(&mut self.hole_body, hole);
                let b = if stats {
                    let mps = crate::memstat::peak_start();
                    let b = crate::preload::timed(0, || self.block());
                    let bytes = crate::memstat::peak_end(mps);
                    LAZY_STATS[why as usize * 2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    LAZY_STATS[why as usize * 2 + 1].fetch_add(bytes.max(0) as u64, std::sync::atomic::Ordering::Relaxed);
                    b
                } else {
                    crate::preload::timed(0, || self.block())
                };
                self.hole_body = outer;
                Some(b?)
            }
        };
        Ok((
            name,
            FnSig {
                konst,
                asyncness,
                unsafe_,
                abi: OptAbi::from(abi),
                generics,
                self_param: Opt::from(self_param.map(|(param, _)| param)),
                self_param_pos: self_param.map_or(0, |(_, pos)| pos),
                params: self.ast.push_list(params),
                variadic,
                ret: OptTyId::from(ret),
                lazy_body: OptTokRange::from(lazy_body),
            },
            body,
        ))
    }

    /// A cfg-stripped fn's `T::LazyBody` at token `lazy_idx`, as the full lex's parse_stripped
    /// takes it: the body lexed alone and validated (a lexical error is the file's; literal
    /// lowering errors are not: a stripped literal is never lowered), then parsed as a block
    /// with no macro scope by a parser of its own, whose gated syntax is the file's.
    fn check_stripped_lazy_body(&mut self, lazy_idx: usize) -> PResult<()> {
        let span = self.toks.span_at(lazy_idx);
        let body = &self.src[span.lo as usize..span.hi as usize];
        let mut lexed = crate::lexer::LexToks::with_capacity(body.len() / 4 + 1);
        crate::lexer::lex_soa_keep_shebang(body, self.edition, &mut lexed).map_err(|e| PErr { pos: e.pos + span.lo, msg: e.msg.into_owned() })?;
        if let (Some(e), _) = crate::lexer::validate_body_soa(body, &lexed, self.edition, span.lo) {
            return Err(PErr { pos: e.pos, msg: e.msg.into_owned() });
        }
        let (open, close) = (self.toks.at(lazy_idx - 1), self.toks.at(lazy_idx + 1));
        let mut toks = crate::lexer::LexToks::with_capacity(lexed.len() + 2);
        toks.push_tok(open);
        for i in 0..lexed.len() - 1 {
            let t = lexed.span_at(i);
            toks.push(lexed.kind_at(i), t.lo + span.lo, t.hi + span.lo);
        }
        toks.push_tok(close);
        toks.push(T::Eof, close.hi, close.hi);
        let mut sub = Parser::new(self.session, self.src, toks, self.edition);
        sub.cfg_out = 1;
        sub.krate = self.krate.clone();
        sub.block()?;
        for &(name, pos) in sub.ast.gated_syntax() {
            self.ast.push_gated_syntax(name, pos);
        }
        Ok(())
    }

    /// The `skip_body::SB_*` flags of `T::LazyBody` token `i` (from the lex, or scanned again).
    fn lazy_flag_at(&self, i: usize) -> u16 {
        if let Ok(k) = self.lazy_meta.binary_search_by_key(&(i as u32), |m| m.tok_idx) {
            return self.lazy_meta[k].flags;
        }
        let open = self.toks.lo_at(i - 1) as usize;
        crate::skip_body::simd_skip_body(self.src, open, self.edition).map_or(u16::MAX, |m| m.flags)
    }

    /// Whether a skeleton lex's fn body with flags `flags` stays one token, to be parsed alone
    /// later (parse_part) exactly as body_outline would let the full lex's body be.
    fn can_defer_lazy(&self, flags: u16) -> bool {
        (self.lazy_auto || self.lazy_bodies) && !self.token_input && (self.lo() as usize) < self.src.len()
            && self.macros.is_some() && flags & crate::skip_body::SKELETON_REJECT_MASK == 0
            && (flags & crate::skip_body::SB_HAS_ANY_MAC == 0 || !self.macros_shadow_pure_builtins())
    }

    /// Whether a pure built-in macro (`skip_body::PURE_EXPR_BUILTINS`) a body here calls could
    /// be another macro: `#[no_implicit_prelude]`, a macro_rules definition in scope or an
    /// import of the name (body_outline's own checks, for every pure name at once).
    fn macros_shadow_pure_builtins(&self) -> bool {
        if self.no_prelude > 0 && self.edition >= 2018 {
            return true;
        }
        let Some(m) = self.macros.as_ref() else { return true };
        let module = self.cur_module();
        m.shadows_pure_builtins(&self.krate, &module)
            || crate::skip_body::PURE_EXPR_BUILTINS.iter().any(|name| self.name_imported(name, self.pos))
    }

    fn ty_noplus_ret(&mut self) -> PResult<TyId> {
        self.ty()
    }

    fn fn_params(&mut self) -> PResult<(Option<(SelfParam, u32)>, Vec<Param>, bool)> {
        self.expect(T::OpenParen)?;
        let mut self_param = None;
        let mut params = Vec::new();
        let mut variadic = false;
        let mut first = true;
        while self.kind() != T::CloseParen {
            let attrs = self.outer_attrs()?;
            if first {
                if let Some(sp) = self.self_param()? {
                    self_param = Some(sp);
                    first = false;
                    if !self.eat(T::Comma) {
                        break;
                    }
                    continue;
                }
            }
            first = false;
            // `...` is last in a C-variadic function: rustc_ast_passes reports it elsewhere
            // only after cfg stripping, so a cfg-stripped function may continue after it
            if self.kind() == T::DotDotDot && crate::macros::uses::recording() {
                // parse_param_general: the name is required (fn items, impl items, trait items from
                // edition 2018; not foreign items): `...` without a pattern is linted
                let required = self.foreign_abi.is_none() && !(self.in_trait && self.in_assoc > 0 && self.edition < 2018);
                if required {
                    let file = self.bctx.as_ref().map_or("", |c| c.path.as_str()).to_string();
                    crate::macros::uses::varargs_without_pattern(&file, self.tok().lo);
                }
            }
            if self.eat(T::DotDotDot) {
                variadic = true;
                if self.eat(T::Comma) && self.cfg_out > 0 { continue; }
                break;
            }
            // `name: ...` variadic
            if self.is_ident() && self.nth(1) == T::Colon && self.nth(2) == T::DotDotDot {
                self.pos += 3;
                variadic = true;
                if self.eat(T::Comma) && self.cfg_out > 0 { continue; }
                break;
            }
            let save = (self.pos,);
            // rustc_parse `parse_param_general`: a 2015 trait method's parameter without a name
            // (`ident :`) is a type
            let res = if self.in_trait && self.edition < 2018 && self.in_assoc > 0 && !self.is_named_param() {
                Err(PErr { pos: self.tok().lo, msg: "anonymous parameter".into() })
            } else {
                self.named_param()
            };
            let (pat, ty) = match res {
                Ok(x) => x,
                Err(e) => {
                    if self.edition >= 2018 {
                        return Err(e);
                    }
                    // 2015 anonymous parameter
                    self.pos = save.0;
                    let ty = self.ty()?;
                    let pat = self.mk_pat(Pat::Wild);
                    (pat, ty)
                }
            };
            params.push(Param { attrs: self.ast.push_list(attrs), pat, ty });
            if !self.eat(T::Comma) {
                break;
            }
        }
        self.expect(T::CloseParen)?;
        Ok((self_param, params, variadic))
    }

    /// rustc_parse `is_named_param`: `ident :`, after an optional `&`, `&&` or `mut`.
    fn is_named_param(&self) -> bool {
        let off = if matches!(self.kind(), T::And | T::AndAnd | T::KwMut) { 1 } else { 0 };
        matches!(self.nth(off), T::Ident | T::RawIdent) && self.nth(off + 1) == T::Colon
    }

    fn named_param(&mut self) -> PResult<(PatId, TyId)> {
        let pat = self.pat_no_or()?;
        self.expect(T::Colon)?;
        let ty = self.ty()?;
        Ok((pat, ty))
    }

    // rustc_parse/src/parser/function.rs::parse_self_param keeps the `self` token's span.
    fn self_param(&mut self) -> PResult<Option<(SelfParam, u32)>> {
        let end = |k: T| matches!(k, T::Comma | T::CloseParen | T::Colon);
        match self.kind() {
            T::KwSelfValue if end(self.nth(1)) => {
                let pos = self.tok().lo;
                self.pos += 1;
                if self.eat(T::Colon) {
                    let ty = self.ty()?;
                    return Ok(Some((SelfParam::Typed(false, ty), pos)));
                }
                Ok(Some((SelfParam::Value(false), pos)))
            }
            T::KwMut if self.nth(1) == T::KwSelfValue && end(self.nth(2)) => {
                let pos = self.toks.lo_at(self.pos + 1);
                self.pos += 2;
                if self.eat(T::Colon) {
                    let ty = self.ty()?;
                    return Ok(Some((SelfParam::Typed(true, ty), pos)));
                }
                Ok(Some((SelfParam::Value(true), pos)))
            }
            T::And => {
                let (lt, n) = if self.nth(1) == T::Lifetime { (Some(self.toks.at(self.pos + 1)), 2) } else { (None, 1) };
                let (m, n2) = if self.nth(n) == T::KwMut { (true, n + 1) } else { (false, n) };
                if self.nth(n2) == T::KwSelfValue && matches!(self.nth(n2 + 1), T::Comma | T::CloseParen) {
                    let pos = self.toks.lo_at(self.pos + n2);
                    self.pos += n2 + 1;
                    let lt = match lt {
                        Some(t) => {
                            let name = &self.tok_text(t)[1..];
                            if !name.starts_with(b"r#") && !matches!(name, b"_" | b"static") && Self::reserved_name(name, self.edition) {
                                return Err(PErr { pos: t.lo, msg: "lifetimes cannot use keyword names".to_string() });
                            }
                            Some(Ident { lo: t.lo, hi: t.hi })
                        }
                        None => None,
                    };
                    Ok(Some((SelfParam::Ref(OptIdent::from(lt), m), pos)))
                } else {
                    Ok(None)
                }
            }
            _ => Ok(None),
        }
    }

    fn tuple_fields(&mut self) -> PResult<List<FieldDef>> {
        self.expect(T::OpenParen)?;
        let mut v = Vec::new();
        while self.kind() != T::CloseParen {
            let attrs = self.outer_attrs()?;
            let vis = self.vis()?;
            let ty_lo = self.lo();
            let ty = self.ty_plus()?;
            let ty_span = (ty_lo, self.prev_hi());
            v.push(FieldDef { attrs: self.ast.push_list(attrs), vis, name: OptIdent::NONE, ty, default: OptExprId::NONE, ty_span });
            if !self.eat(T::Comma) {
                break;
            }
        }
        self.expect(T::CloseParen)?;
        Ok(self.ast.push_list(v))
    }

    fn named_fields(&mut self) -> PResult<List<FieldDef>> {
        self.expect(T::OpenBrace)?;
        let mut v = Vec::new();
        while self.kind() != T::CloseBrace {
            let attrs = self.outer_attrs()?;
            let vis = self.vis()?;
            let name = self.ident_tok()?;
            self.expect(T::Colon)?;
            let ty_lo = self.lo();
            let ty = self.ty_plus()?;
            let ty_span = (ty_lo, self.prev_hi());
            let default = if self.kind() == T::Eq {
                self.ast.push_gated_syntax("default_field_values", self.tok().lo);
                self.pos += 1;
                Some(self.expr()?)
            } else { None };
            v.push(FieldDef { attrs: self.ast.push_list(attrs), vis, name: OptIdent::from(Some(name)), ty, default: OptExprId::from(default), ty_span });
            if self.kind() == T::Comma && self.doc_before() {
                return self.err("E0585: found a documentation comment that doesn't document anything");
            }
            if !self.eat(T::Comma) {
                break;
            }
        }
        self.expect(T::CloseBrace)?;
        Ok(self.ast.push_list(v))
    }

    fn trait_item(&mut self, name: &mut Ident, unsafe_: bool, auto: bool) -> PResult<ItemKind> {
        *name = self.ident_tok()?;
        let mut generics = self.generics()?;
        if self.eat(T::Eq) {
            let b = self.bounds()?;
            self.where_clause(&mut generics)?;
            self.expect(T::Semi)?;
            return Ok(ItemKind::TraitAlias(self.ast.push_row(TraitAliasItem { generics, bounds: b })));
        }
        let mut supers = if self.eat(T::Colon) { self.bounds()? } else { List::EMPTY };
        self.where_clause(&mut generics)?;
        // `trait F where Self: Copy + Neg<Output = Self>` is `trait F: Copy + Neg<..>` (rustc:
        // where-clauses on Self are the trait's supertraits, super_predicates_of)
        let mut more = Vec::new();
        for w in self.ast.list(generics.where_) {
            if let WherePred::Bound { ty, bounds, hrtb } = w {
                if hrtb.is_empty() && matches!(self.ast.ty(*ty), Ty::Path(p) if p.no_qself() && matches!(self.ast.segs(p.segs), [s] if self.ast.seg_kind(*s) == SegKind::SelfType && self.ast.seg_args(*s).is_none())) {
                    more.extend_from_slice(self.ast.list(*bounds));
                }
            }
        }
        if !more.is_empty() {
            let mut v = self.ast.list(supers).to_vec();
            v.extend(more);
            supers = self.ast.push_list(v);
        }
        let outer_trait = std::mem::replace(&mut self.in_trait, true);
        let items = self.assoc_items();
        self.in_trait = outer_trait;
        let items = items?;
        Ok(ItemKind::Trait(self.ast.push_row(TraitItem { unsafe_, auto, generics, supers, items })))
    }

    fn assoc_items(&mut self) -> PResult<List<ItemId>> {
        self.expect(T::OpenBrace)?;
        // inner attributes (`impl X { #![cfg(..)] .. }`) apply to the enclosing item
        let mut inner = Vec::new();
        self.inner_attrs(&mut inner)?;
        self.in_assoc += 1;
        let items = self.items_until(T::CloseBrace);
        self.in_assoc -= 1;
        let items = items?;
        self.expect(T::CloseBrace)?;
        // rustc_ast_passes `check_item_in_assoc_context`: only fns, consts and types are members
        // (a `static` is a member of an `extern` block, not of an impl or a trait)
        for &id in &items {
            let what = match self.ast.item(id).kind {
                ItemKind::Struct(_) => "struct",
                ItemKind::Enum(_) => "enum",
                ItemKind::Union(_) => "union",
                ItemKind::Trait(_) => "trait",
                ItemKind::Impl(_) => "implementation",
                ItemKind::Mod(_) => "module",
                ItemKind::Use(_) => "`use` import",
                ItemKind::ExternCrate(_) => "extern crate",
                ItemKind::Static(..) if self.foreign_abi.is_none() => "static",
                _ => continue,
            };
            let lo = self.ast.item(id).lo;
            return Err(PErr { pos: lo, msg: format!("{what} is not supported in `trait`s or `impl`s") });
        }
        // (after the member items, which are items of their own)
        self.pending_inner.extend(inner);
        Ok(self.ast.push_list(items))
    }

    // rustc_ast_lowering/src/item.rs:795: foreign functions inherit the block ABI
    // and default to unsafe; an explicit `safe fn` overrides only the safety.
    fn foreign_items(&mut self, abi: Option<Ident>) -> PResult<List<ItemId>> {
        let saved = self.foreign_abi;
        self.foreign_abi = Some(abi);
        let outer_trait = std::mem::replace(&mut self.in_trait, false);
        let items = self.assoc_items();
        self.in_trait = outer_trait;
        self.foreign_abi = saved;
        let items = items?;
        // rustc_parse `parse_item_kind` in an extern block: `const` is not a foreign item
        for &id in self.ast.list(items) {
            let it = self.ast.item(id);
            if matches!(it.kind, ItemKind::Const(..)) {
                return Err(PErr { pos: it.lo, msg: "extern items cannot be `const`".into() });
            }
        }
        Ok(items)
    }

    fn impl_generics_ahead(&self) -> bool {
        if self.kind() != T::Lt {
            return false;
        }
        match self.nth(1) {
            T::Lifetime | T::Gt | T::KwConst | T::Pound => true,
            T::Ident | T::RawIdent => matches!(self.nth(2), T::Gt | T::Comma | T::Colon | T::Eq),
            _ => false,
        }
    }

    fn impl_item(&mut self, unsafe_: bool, default_: bool) -> PResult<ItemKind> {
        let mut generics = if self.impl_generics_ahead() { self.generics()? } else { Generics::default() };
        // `impl const Trait`
        if self.kind() == T::KwConst {
            self.pos += 1;
        }
        let negative = self.eat(T::Not);
        let first = self.ty_impl_header()?;
        let (trait_, self_ty) = if self.eat(T::KwFor) {
            let p = match self.ast.ty(first) {
                Ty::Path(p) => p.clone(),
                _ => return self.err("expected trait path in impl"),
            };
            (Some(p), self.ty_impl_header()?)
        } else {
            (None, first)
        };
        self.where_clause(&mut generics)?;
        let outer_trait = std::mem::replace(&mut self.in_trait, false);
        let items = self.assoc_items();
        self.in_trait = outer_trait;
        let items = items?;
        Ok(ItemKind::Impl(self.ast.push_row(ImplItem { unsafe_, builtin_derive: false, default_, generics, negative, trait_: OptPath::from(trait_), self_ty, items })))
    }

    fn ty_impl_header(&mut self) -> PResult<TyId> {
        // An impl's self type allows `+` bounds, including bare trait objects before 2021.
        self.ty_plus()
    }

    // ------------------------------------------------------------ use trees

    fn use_tree(&mut self) -> PResult<UseTree> {
        self.use_tree_in(None, false)
    }

    /// `prefix`: the kind of the last segment of the path before this tree; `in_group`: the tree
    /// is an element of a `{..}` list (rustc_resolve build_reduced_graph: `{self}` names its prefix).
    fn use_tree_in(&mut self, prefix: Option<SegKind>, in_group: bool) -> PResult<UseTree> {
        match self.kind() {
            T::Star => {
                self.pos += 1;
                Ok(UseTree::Glob)
            }
            T::OpenBrace => {
                self.pos += 1;
                let mut v = Vec::new();
                while self.kind() != T::CloseBrace {
                    self.eat(T::PathSep);
                    v.push(self.use_tree_in(prefix, true)?);
                    if !self.eat(T::Comma) {
                        break;
                    }
                }
                self.expect(T::CloseBrace)?;
                Ok(UseTree::Group(self.ast.push_list(v)))
            }
            _ => {
                // `_` only renames (`as _`); as a path segment it is a reserved identifier
                if self.is_word(0, b"_") {
                    return self.err("expected identifier, found reserved identifier `_`");
                }
                let seg = self.path_seg_name()?;
                let kind = self.ast.seg_kind(seg);
                if self.eat(T::PathSep) {
                    let rest = self.use_tree_in(Some(kind), false)?;
                    Ok(UseTree::Path(seg, self.ast.push_use_tree(rest)))
                } else {
                    let rename = if self.eat(T::KwAs) { Some(self.ident_or_underscore()?) } else { None };
                    // rustc_resolve: importing a path keyword without renaming it
                    if rename.is_none() && self.cfg_out == 0 {
                        let named = if kind == SegKind::SelfValue && (in_group || prefix.is_some()) { prefix.unwrap_or(kind) } else { kind };
                        if matches!(named, SegKind::SelfValue | SegKind::Super | SegKind::Crate) {
                            let e = PErr { pos: self.ast.seg_name(seg).lo, msg: "imports need to be explicitly named".to_string() };
                            self.pending_shape.push((TokRange { lo: 0, hi: 0 }, Some(e)));
                        }
                    }
                    Ok(UseTree::Name(seg, OptIdent::from(rename)))
                }
            }
        }
    }

    fn path_seg_name(&mut self) -> PResult<PathSeg> {
        let t = self.tok();
        if let Some(m) = self.reserved_ident(t) {
            return Err(PErr { pos: t.lo, msg: m });
        }
        let kind = match t.kind {
            T::Ident | T::RawIdent => SegKind::Ident,
            T::KwSelfValue => SegKind::SelfValue,
            T::KwSelfType => SegKind::SelfType,
            T::KwSuper => SegKind::Super,
            T::KwCrate => SegKind::Crate,
            _ => return self.err("expected path segment"),
        };
        self.pos += 1;
        Ok(self.ast.mk_path_seg(kind, Ident { lo: t.lo, hi: t.hi }, GenericArgsId::NONE))
    }

    // ------------------------------------------------------------ generics

    fn generics(&mut self) -> PResult<Generics> {
        let mut g = Generics::default();
        if !self.eat_lt() {
            return Ok(g);
        }
        let mut params = Vec::new();
        loop {
            if self.eat_gt() {
                break;
            }
            let attrs = self.outer_attrs()?;
            let attrs = self.ast.push_list(attrs);
            if self.kind() == T::Lifetime {
                let t = self.lifetime_tok()?;
                let mut bounds = Vec::new();
                if self.eat(T::Colon) {
                    while self.kind() == T::Lifetime {
                        let b = self.lifetime_tok()?;
                        bounds.push(b);
                        if !self.eat(T::Plus) {
                            break;
                        }
                    }
                }
                let bounds = self.ast.push_list(bounds);
                params.push(GenericParam { attrs, name: t, kind: GenericParamKind::Lifetime(bounds) });
            } else if self.eat(T::KwConst) {
                let name = self.ident_tok()?;
                self.expect(T::Colon)?;
                let ty = self.ty()?;
                let def = if self.eat(T::Eq) { Some(self.const_arg()?) } else { None };
                params.push(GenericParam { attrs, name, kind: GenericParamKind::Const(ty, OptExprId::from(def)) });
            } else {
                let name = self.ident_tok()?;
                let bounds = if self.eat(T::Colon) { self.bounds()? } else { List::EMPTY };
                let def = if self.eat(T::Eq) { Some(self.ty_plus()?) } else { None };
                params.push(GenericParam { attrs, name, kind: GenericParamKind::Type(bounds, OptTyId::from(def)) });
            }
            if !self.eat(T::Comma) {
                self.expect_gt()?;
                break;
            }
        }
        g.params = self.ast.push_list(params);
        Ok(g)
    }

    fn hrtb(&mut self) -> PResult<List<GenericParam>> {
        if self.kind() == T::KwFor && self.nth(1) == T::Lt {
            self.pos += 1;
            let params = self.generics()?.params;
            // ast_validation `check_late_bound_lifetime_defs`: a binder's lifetimes take no bounds
            if self.cfg_out == 0 {
                for gp in self.ast.list(params) {
                    if let GenericParamKind::Lifetime(bs) = gp.kind {
                        if let Some(b) = self.ast.list(bs).first() {
                            return Err(PErr { pos: b.lo, msg: "bounds cannot be used in this context".into() });
                        }
                    }
                }
            }
            Ok(params)
        } else {
            Ok(List::EMPTY)
        }
    }

    fn where_clause(&mut self, g: &mut Generics) -> PResult<()> {
        if !self.eat(T::KwWhere) {
            return Ok(());
        }
        let mut preds = self.ast.list(g.where_).to_vec();
        // rustc choose_generics_over_qpath: `where<T>` generics are reserved for future use
        if self.kind() == T::Lt && (matches!(self.nth(1), T::Gt | T::Lifetime)
            || (matches!(self.nth(1), T::Ident) && matches!(self.nth(2), T::Gt | T::Comma | T::Colon | T::Eq))) {
            return self.err("generic parameters on `where` clauses are reserved for future use");
        }
        loop {
            match self.kind() {
                T::OpenBrace | T::Semi | T::Eq | T::Eof => break,
                T::Lifetime => {
                    let t = self.lifetime_tok()?;
                    self.expect(T::Colon)?;
                    let mut bs = Vec::new();
                    while self.kind() == T::Lifetime {
                        let b = self.lifetime_tok()?;
                        bs.push(b);
                        if !self.eat(T::Plus) {
                            break;
                        }
                    }
                    let bs = self.ast.push_list(bs);
                    preds.push(WherePred::Lifetime(t, bs));
                }
                _ => {
                    let hrtb = self.hrtb()?;
                    let ty = self.ty()?;
                    self.expect(T::Colon)?;
                    let bounds = self.bounds()?;
                    preds.push(WherePred::Bound { hrtb, ty, bounds });
                }
            }
            if !self.eat(T::Comma) {
                break;
            }
        }
        g.where_ = self.ast.push_list(preds);
        Ok(())
    }

    fn at_bound_start(&self) -> bool {
        match self.kind() {
            T::Lifetime | T::Question | T::KwFor | T::Ident | T::RawIdent | T::PathSep | T::KwSelfType | T::KwSuper
            | T::KwCrate | T::KwSelfValue | T::Tilde | T::OpenParen | T::KwConst | T::KwAsync => true,
            T::KwUse => true,
            _ => false,
        }
    }

    /// `+`, or the `+` of a `+=` (`<T: Clone += ()>`: a trailing bound `+` before a default's `=`).
    fn eat_plus(&mut self) -> bool {
        self.break_and_eat(T::Plus)
    }

    fn bounds(&mut self) -> PResult<List<Bound>> {
        let mut v = Vec::new();
        while self.at_bound_start() {
            v.push(self.bound()?);
            if !self.eat_plus() {
                break;
            }
        }
        Ok(self.ast.push_list(v))
    }

    fn bound(&mut self) -> PResult<Bound> {
        if self.kind() == T::Lifetime {
            return Ok(Bound::Lifetime(self.lifetime_tok()?));
        }
        if self.kind() == T::KwUse && self.nth(1) == T::Lt {
            self.pos += 1;
            let args = self.generic_args_angle()?;
            return Ok(Bound::Use(args));
        }
        let paren = self.eat(T::OpenParen);
        // rustc_parse parse_trait_bound: the binder, then the modifiers (`for<'a> ?Tr` is an error, as is a
        // binder after the modifiers)
        let binder = self.kind() == T::KwFor && self.nth(1) == T::Lt;
        let hrtb = self.hrtb()?;
        let mut konst = false;
        if self.kind() == T::Tilde && self.nth(1) == T::KwConst {
            self.pos += 2;
            konst = true;
        } else if self.kind() == T::KwConst {
            self.pos += 1;
            konst = true;
        }
        let async_pos = self.tok().lo;
        let async_ = self.eat(T::KwAsync);
        if async_ { self.ast.push_gated_syntax("async_trait_bounds", async_pos); }
        let maybe = self.eat(T::Question);
        if binder && maybe {
            return self.err("`for<...>` binder not allowed with `?` trait polarity modifier");
        }
        if self.kind() == T::KwFor && self.nth(1) == T::Lt {
            let _ = self.hrtb()?;
            return self.err("`for<...>` binder should be placed before trait bound modifiers");
        }
        if self.frags_at(self.tok().lo) & TY_START != 0 {
            return self.err("expected a trait, found type");
        }
        let path = self.path(false)?;
        if paren {
            self.expect(T::CloseParen)?;
        }
        Ok(Bound::Trait { hrtb, maybe, konst, async_, path })
    }

    // ------------------------------------------------------------ paths

    // rustc_resolve ident.rs: resolve_path sends `$crate` to resolve_crate_root,
    // including under no_implicit_prelude. Its spelling remains one macro token.
    fn at_dollar_crate(&self) -> bool {
        self.kind() == T::Ident && self.tok_text(self.tok()).starts_with(b"__relax_crate_")
    }

    /// Path in expression mode (`expr == true`: generics need `::<`) or type mode.
    pub fn path(&mut self, expr: bool) -> PResult<Path> {
        // rustc_parse parser/path.rs: parse_path_inner; parser/mod.rs: eat_metavar_seq.
        // A captured path uses type syntax only inside its invisible delimiters.
        if let Some(hi) = self.path_fragment_end(self.tok().lo) {
            if let Some(last) = (self.pos..self.toks.len()).find(|&i| self.toks.at(i).hi == hi) {
                let end = last + 1;
                let next = self.toks.at(end);
                self.toks.edit(end, |t| *t = Tok { kind: T::Eof, lo: hi, hi });
                let result = self.path_unfragmented(false);
                let complete = self.pos == end;
                self.toks.edit(end, |t| *t = next);
                let path = result?;
                if !complete { return self.err("unexpected token in path fragment"); }
                return Ok(path);
            }
        }
        self.path_unfragmented(expr)
    }

    fn path_unfragmented(&mut self, expr: bool) -> PResult<Path> {
        let lo = self.lo();
        let mut qself = QSelfId::NONE;
        let mut global = self.at_dollar_crate();
        if self.kind() == T::Lt || self.kind() == T::Shl {
            self.eat_lt();
            let ty = self.ty()?;
            let trait_path = if self.eat(T::KwAs) { Some(self.path(false)?) } else { None };
            self.expect_gt()?;
            let base = self.ast.base_of(14);
            let qselfs = &mut self.ast.cold_mut().qselfs;
            qself = QSelfId(base + qselfs.len() as u32);
            qselfs.push(QSelf { ty, trait_path: OptPath::from(trait_path) });
            self.expect(T::PathSep)?;
        } else if self.eat(T::PathSep) {
            global = true;
        }
        let mut segs = std::mem::take(&mut self.path_buf);
        loop {
            let mut seg = self.path_seg_name()?;
            // generic args
            if expr {
                if self.kind() == T::PathSep && matches!(self.nth(1), T::Lt | T::Shl | T::LArrow) {
                    self.pos += 1;
                    let args = self.generic_args_angle()?;
                    self.ast.set_path_seg_args(&mut seg, args);
                }
            } else {
                if self.kind() == T::PathSep && matches!(self.nth(1), T::Lt | T::Shl | T::LArrow) {
                    self.pos += 1;
                }
                if matches!(self.kind(), T::Lt | T::Shl | T::LArrow) {
                    let args = self.generic_args_angle()?;
                    self.ast.set_path_seg_args(&mut seg, args);
                } else if self.kind() == T::OpenParen && self.ast.seg_kind(seg) == SegKind::Ident {
                    // Fn(A, B) -> C sugar
                    self.pos += 1;
                    let mut tys = Vec::new();
                    while self.kind() != T::CloseParen {
                        tys.push(self.ty_plus()?);
                        if !self.eat(T::Comma) {
                            break;
                        }
                    }
                    self.expect(T::CloseParen)?;
                    let ret = if self.eat(T::RArrow) { Some(self.ty()?) } else { None };
                    let tys = self.ast.push_list(tys);
                    let row = self.ast.push_row(ParenArgsRow { inputs: tys, ret: OptTyId::from(ret) });
                    let args = self.ast.push_gargs(GenericArgs::paren(row));
                    self.ast.set_path_seg_args(&mut seg, args);
                }
            }
            segs.push(seg);
            if self.kind() == T::PathSep && matches!(self.nth(1), T::Ident | T::RawIdent | T::KwSelfValue | T::KwSelfType | T::KwSuper | T::KwCrate) {
                self.pos += 1;
                continue;
            }
            break;
        }
        let path = Path { segs: self.mk_segs_q(&segs, global, qself), lo };
        segs.clear();
        self.path_buf = segs;
        Ok(path)
    }

    /// Stores a path's segments in the tree's segment array.
    pub fn mk_segs(&mut self, v: impl AsRef<[PathSeg]>, global: bool) -> SegList {
        self.mk_segs_q(v, global, QSelfId::NONE)
    }

    /// Stores a path's segments; a qualified path's QSelf id goes in a placeholder segment
    /// just before them (Ast::qself).
    pub fn mk_segs_q(&mut self, v: impl AsRef<[PathSeg]>, global: bool, qself: QSelfId) -> SegList {
        if qself.is_some() {
            let seg = self.ast.mk_path_seg(SegKind::Ident, Ident::default(), GenericArgsId(qself.0));
            self.ast.path_segs.push(seg);
        }
        let lo = self.ast.base_of(5) + self.ast.path_segs.len() as u32;
        let v = v.as_ref();
        let len = v.len() as u32;
        self.ast.path_segs.extend_from_slice(v);
        let segs = SegList::new(lo, len, global);
        if qself.is_some() { segs.with_qself() } else { segs }
    }

    fn generic_args_angle(&mut self) -> PResult<GenericArgsId> {
        if !self.eat_lt() {
            return self.err("expected `<`");
        }
        let mut v: Vec<GenericArg> = Vec::new();
        loop {
            if self.eat_gt() {
                break;
            }
            let arg = match self.kind() {
                T::Lifetime => {
                    GenericArg::lifetime(self.lifetime_tok()?)
                }
                T::Ident | T::RawIdent if self.nth(1) == T::Eq => {
                    let name = self.ident_tok()?;
                    self.pos += 1;
                    let ty = self.ty_plus()?;
                    GenericArg::binding(self.ast.push_row(GenericBindingRow { name, args: GenericArgsId::NONE, ty }))
                }
                T::Ident | T::RawIdent if self.nth(1) == T::Colon => {
                    let name = self.ident_tok()?;
                    self.pos += 1;
                    let bounds = self.bounds()?;
                    GenericArg::constraint(self.ast.push_row(GenericConstraintRow { name, args: GenericArgsId::NONE, bounds }))
                }
                // `Item<'a> = T` / `Item<'a>: Bound`; a path segment's `::<` form too
                // (rustc_parse parser/path.rs: parse_angle_arg reads a type, then reinterprets a one-segment path
                // before `=` / `:` as the associated item with its generic arguments)
                T::Ident | T::RawIdent if (matches!(self.nth(1), T::Lt | T::Shl | T::LArrow)
                    || (self.nth(1) == T::PathSep && matches!(self.nth(2), T::Lt | T::Shl | T::LArrow))) && self.gat_binding_ahead() => {
                    let name = self.ident_tok()?;
                    self.eat(T::PathSep);
                    let ga = self.generic_args_angle()?;
                    if self.eat(T::Colon) {
                        let bounds = self.bounds()?;
                        GenericArg::constraint(self.ast.push_row(GenericConstraintRow { name, args: ga, bounds }))
                    } else {
                        self.expect(T::Eq)?;
                        let ty = self.ty_plus()?;
                        GenericArg::binding(self.ast.push_row(GenericBindingRow { name, args: ga, ty }))
                    }
                }
                T::OpenBrace | T::Int | T::Float | T::Str | T::Char | T::Byte | T::KwTrue | T::KwFalse | T::Minus => {
                    GenericArg::const_(self.const_arg()?)
                }
                _ => GenericArg::ty(self.ty_plus()?),
            };
            // rustc_ast_passes: generic arguments come before the first constraint
            if !matches!(arg.kind(), GenericArgKind::Binding(_) | GenericArgKind::Constraint(_))
                && v.iter().any(|a| matches!(a.kind(), GenericArgKind::Binding(_) | GenericArgKind::Constraint(_)))
            {
                // an AST validation error: only reported once the enclosing item is configured in
                if self.cfg_out == 0 {
                    let e = self.err::<()>("generic arguments must come before the first constraint").unwrap_err();
                    self.pending_shape.push((TokRange { lo: 0, hi: 0 }, Some(e)));
                }
            }
            v.push(arg);
            if !self.eat(T::Comma) {
                self.expect_gt()?;
                break;
            }
        }
        let v = self.ast.push_list(v);
        Ok(self.ast.push_gargs(GenericArgs::angle(v)))
    }

    fn gat_binding_ahead(&self) -> bool {
        // Ident < ... > = or Ident < ... > :  (also `Ident :: < ... >`)
        let mut i = self.pos + 1 + usize::from(self.nth(1) == T::PathSep);
        let mut depth = 0i32;
        loop {
            match self.toks.kind_at(i) {
                T::Lt | T::LArrow => depth += 1,
                T::Shl => depth += 2,
                T::Gt => depth -= 1,
                T::Shr => depth -= 2,
                // `Item<'a>=T`: the `>=` closes the arguments and is the binding's `=`
                T::Ge if depth == 1 => return true,
                T::ShrEq if depth == 2 => return true,
                T::Ge => depth -= 1,
                T::ShrEq => depth -= 2,
                T::Eof | T::Semi => return false,
                // a const argument block `{ .. }`: skip to its end
                T::OpenBrace => {
                    let mut braces = 0i32;
                    loop {
                        match self.toks.kind_at(i) {
                            T::OpenBrace => braces += 1,
                            T::CloseBrace => braces -= 1,
                            T::Eof => return false,
                            _ => {}
                        }
                        if braces == 0 { break; }
                        i += 1;
                    }
                }
                _ => {}
            }
            i += 1;
            if depth < 0 {
                return false;
            }
            if depth == 0 {
                return matches!(self.toks.kind_at(i), T::Eq | T::Colon);
            }
        }
    }

    /// A const generic argument: a constant's body (`anon_const`).
    fn const_arg(&mut self) -> PResult<ExprId> {
        self.anon_const(Self::const_arg_here)
    }

    /// `f` parsing a constant's body: an array length, a repeat count, an inline `const` block, a
    /// const generic argument. Inside a fn body it is evaluated apart from the body (a generic
    /// fn's inline const where the fn is instantiated, in whichever crate), so the late inputs it
    /// reads are no hole reads (sip LATE_HOLE), as an item's are not (`item`): they stay in the
    /// check verdict keys of the crates above.
    fn anon_const<R>(&mut self, f: impl FnOnce(&mut Self) -> PResult<R>) -> PResult<R> {
        let outer = std::mem::replace(&mut self.hole_body, false);
        let r = f(self);
        self.hole_body = outer;
        r
    }

    fn const_arg_here(&mut self) -> PResult<ExprId> {
        let lo = self.lo();
        match self.kind() {
            T::OpenBrace => {
                let b = self.block()?;
                Ok(self.mk_expr(ExprKind::Block(b, OptIdent::NONE), lo))
            }
            T::Minus => {
                self.pos += 1;
                let e = self.lit_expr()?;
                Ok(self.mk_expr(ExprKind::Unary(UnOp::Neg, e), lo))
            }
            T::Ident | T::RawIdent => {
                let p = self.path(true)?;
                Ok(self.mk_expr(ExprKind::Path(p), lo))
            }
            _ => self.lit_expr(),
        }
    }

    fn lit_expr(&mut self) -> PResult<ExprId> {
        let lo = self.lo();
        let k = match self.kind() {
            T::Int => LitKind::Int,
            T::Float => LitKind::Float,
            T::Str => LitKind::Str,
            T::ByteStr => LitKind::ByteStr,
            T::CStr => LitKind::CStr,
            T::RawStr => LitKind::RawStr,
            T::Char => LitKind::Char,
            T::Byte => LitKind::Byte,
            T::KwTrue => LitKind::Bool(true),
            T::KwFalse => LitKind::Bool(false),
            _ => return self.err("expected literal"),
        };
        // a literal of an expansion was not cooked by the file's token validation (it was a macro
        // argument): rustc reports its suffix where it lowers it, which cfg-stripped code is not
        if self.exp_depth > 0 && self.cfg_out == 0 {
            let t = self.tok();
            let cooked = match k {
                LitKind::Int | LitKind::Float => crate::lexer::validate_number(self.tok_text(t), k == LitKind::Float),
                LitKind::Bool(_) => Ok(()),
                _ => crate::lexer::validate_quoted(self.tok_text(t)),
            };
            if let Err(msg) = cooked {
                return Err(PErr { pos: t.lo, msg });
            }
        }
        self.pos += 1;
        Ok(self.mk_expr(ExprKind::Lit(k), lo))
    }

    // ------------------------------------------------------------ types

    pub fn ty(&mut self) -> PResult<TyId> {
        self.ty_inner(false)
    }
    /// rustc parse_ty: a type where `+` bounds may follow (a `$t:ty` fragment, a generic argument)
    pub(crate) fn ty_plus(&mut self) -> PResult<TyId> {
        self.ty_inner(true)
    }

    /// The cursor is at the start of a `$s:stmt` fragment (rustc's `MetaVarKind::Stmt` invisible
    /// group): only a statement parses there.
    #[inline]
    fn at_stmt_frag(&self) -> bool {
        self.frags_at(self.lo()) & STMT_START != 0
    }

    /// rustc's error for a `stmt` fragment where `what` is expected (token_descr names the
    /// fragment: "expected item, found `stmt` metavariable").
    fn stmt_frag_err<X>(&self, what: &str) -> PResult<X> {
        Err(PErr { pos: self.lo(), msg: format!("expected {what}, found `stmt` metavariable") })
    }

    pub(super) fn ty_fragment_end(&self, lo: u32) -> Option<u32> {
        if self.frags_at(lo) & TY_START != 0 { self.frag_groups.get(&lo).copied() } else { None }
    }

    fn path_fragment_end(&self, lo: u32) -> Option<u32> {
        if self.frags_at(lo) & PATH_START != 0 { self.frag_groups.get(&lo).copied() } else { None }
    }

    pub(super) fn fragment_group(&self, lo: u32) -> Option<(u32, u32)> {
        let end = *self.frag_groups.get(&lo)?;
        let kinds = self.frags_at(lo);
        let mut flags = 0;
        if kinds & TY_START != 0 { flags |= crate::macros::TY_FRAG; }
        if kinds & PATH_START != 0 { flags |= crate::macros::PATH_FRAG; }
        if kinds & BLOCK_START != 0 { flags |= crate::macros::BLOCK_FRAG; }
        if kinds & STMT_START != 0 { flags |= crate::macros::STMT_FRAG; }
        match self.meta_frags.get(&lo) {
            Some(&"expr") => flags |= crate::macros::EXPR_FRAG,
            Some(&"literal") => flags |= crate::macros::LIT_FRAG,
            _ => {}
        }
        Some((end, flags))
    }

    fn ty_inner(&mut self, plus: bool) -> PResult<TyId> {
        if self.at_stmt_frag() { return self.stmt_frag_err("type"); }
        // rustc_parse parser/ty.rs: parse_ty_common; parser/mod.rs: eat_metavar_seq.
        // Reparse a captured type inside invisible delimiters (`as $t << n`).
        if let Some(hi) = self.ty_fragment_end(self.tok().lo) {
            if let Some(last) = (self.pos..self.toks.len()).find(|&i| self.toks.at(i).hi == hi) {
                let end = last + 1;
                let next = self.toks.at(end);
                self.toks.edit(end, |t| *t = Tok { kind: T::Eof, lo: hi, hi });
                let result = self.ty_unfragmented(true);
                let complete = self.pos == end;
                self.toks.edit(end, |t| *t = next);
                let ty = result?;
                if !complete { return self.err("unexpected token in type fragment"); }
                return Ok(ty);
            }
        }
        self.ty_unfragmented(plus)
    }

    fn ty_unfragmented(&mut self, plus: bool) -> PResult<TyId> {
        let t = match self.kind() {
            T::OpenParen => {
                self.pos += 1;
                if self.eat(T::CloseParen) {
                    Ty::Tuple(List::EMPTY)
                } else {
                    // a type takes no attributes: a doc comment before a tuple element
                    if let Some(pos) = self.doc_before_pos() { return Err(PErr { pos, msg: "expected type, found doc comment".into() }); }
                    let first = self.ty_plus()?;
                    if self.eat(T::CloseParen) {
                        Ty::Paren(first)
                    } else {
                        let mut v = vec![first];
                        while self.eat(T::Comma) {
                            if self.kind() == T::CloseParen {
                                break;
                            }
                            if let Some(pos) = self.doc_before_pos() { return Err(PErr { pos, msg: "expected type, found doc comment".into() }); }
                            v.push(self.ty_plus()?);
                        }
                        self.expect(T::CloseParen)?;
                        Ty::Tuple(self.ast.push_list(v))
                    }
                }
            }
            T::Not => {
                self.pos += 1;
                Ty::Never
            }
            T::And | T::AndAnd => {
                self.eat_amp();
                let lt = if self.kind() == T::Lifetime {
                    Some(self.lifetime_tok()?)
                } else {
                    None
                };
                let m = self.eat(T::KwMut);
                let inner = self.ty_inner(false)?;
                Ty::Ref(m, OptIdent::from(lt), inner)
            }
            T::Star => {
                self.pos += 1;
                let m = if self.eat(T::KwMut) {
                    true
                } else {
                    self.expect(T::KwConst)?;
                    false
                };
                let inner = self.ty_inner(false)?;
                Ty::Ptr(m, inner)
            }
            T::OpenBracket => {
                self.pos += 1;
                let elem = self.ty_plus()?;
                if self.eat(T::Semi) {
                    let n = self.anon_const(Self::expr)?;
                    self.expect(T::CloseBracket)?;
                    Ty::Array(elem, n)
                } else {
                    self.expect(T::CloseBracket)?;
                    Ty::Slice(elem)
                }
            }
            T::KwFn | T::KwUnsafe | T::KwExtern => self.fn_ptr_ty(List::EMPTY)?,
            T::KwFor => {
                let hrtb = self.hrtb()?;
                if matches!(self.kind(), T::KwFn | T::KwUnsafe | T::KwExtern) {
                    self.fn_ptr_ty(hrtb)?
                } else {
                    let path = self.path(false)?;
                    let mut b = vec![Bound::Trait { hrtb, maybe: false, konst: false, async_: false, path }];
                    while self.eat(T::Plus) {
                        if !self.at_bound_start() {
                            break;
                        }
                        b.push(self.bound()?);
                    }
                    Ty::DynTrait(self.ast.push_list(b), false)
                }
            }
            T::KwImpl => {
                self.pos += 1;
                Ty::ImplTrait(self.bounds()?)
            }
            T::KwDyn => {
                self.pos += 1;
                Ty::DynTrait(self.bounds()?, true)
            }
            T::Ident if self.edition < 2018 && self.is_word(0, b"dyn") && matches!(self.nth(1), T::Ident | T::RawIdent | T::KwCrate | T::KwSelfValue | T::KwSelfType | T::KwSuper | T::KwFor | T::Question | T::Lifetime | T::OpenParen) => {
                // rustc_parse can_begin_dyn_bound_in_edition_2015: a path start except `::`, `<`, `<<`
                self.pos += 1;
                Ty::DynTrait(self.bounds()?, true)
            }
            T::Ident if self.is_word(0, b"_") => {
                self.pos += 1;
                Ty::Infer
            }
            T::DotDotDot => {
                self.pos += 1;
                Ty::CVarArgs
            }
            T::Question => {
                // `?Sized` as a bare trait object (2015) in bounds-like position
                let b = self.bounds()?;
                Ty::DynTrait(b, false)
            }
            T::Ident | T::RawIdent | T::PathSep | T::Lt | T::Shl | T::KwSelfType | T::KwSelfValue | T::KwSuper | T::KwCrate => {
                if self.mac_ahead() {
                    let mlo = self.lo();
                    let path = self.path(true)?;
                    self.expect(T::Not)?;
                    let (delim, toks) = self.delim_tt()?;
                    if let Some(def) = self.rules_macro(&path) {
                        let start = self.expand_call(&def, toks, mlo)?;
                        return self.in_expansion(start, |p| p.ty());
                    }
                    let args = self.mac_args(&path, toks);
                    { let m = self.ast.push_row(MacCall { path, delim, toks, args }); Ty::Mac(m) }
                } else {
                    let path = self.path(false)?;
                    if plus && self.eat_plus() {
                        // rustc parse_remaining_bounds: a path followed by `+` is a bare trait
                        // object (even a trailing `+`); its edition is checked when lowering.
                        let mut b = vec![Bound::Trait { hrtb: List::EMPTY, maybe: false, konst: false, async_: false, path }];
                        while self.at_bound_start() {
                            b.push(self.bound()?);
                            if !self.eat_plus() {
                                break;
                            }
                        }
                        Ty::DynTrait(self.ast.push_list(b), false)
                    } else {
                        Ty::Path(path)
                    }
                }
            }
            _ => return self.err("expected type"),
        };
        Ok(self.mk_ty(t))
    }

    fn fn_ptr_ty(&mut self, hrtb: List<GenericParam>) -> PResult<Ty> {
        let unsafe_ = self.eat(T::KwUnsafe);
        let abi = if self.eat(T::KwExtern) { Some(self.abi()?) } else { None };
        self.expect(T::KwFn)?;
        self.expect(T::OpenParen)?;
        let mut params = Vec::new();
        let mut variadic = false;
        while self.kind() != T::CloseParen {
            let _ = self.outer_attrs()?;
            if params.is_empty() && self.self_param()?.is_some() {
                // `fn(self)`, `fn(&mut self)`, `fn(self: T)`: accepted by the parser (rejected later)
                if !self.eat(T::Comma) {
                    break;
                }
                continue;
            }
            if self.eat(T::DotDotDot) {
                variadic = true;
                break;
            }
            // `mut self` (parsed as a parameter, rejected later)
            if self.kind() == T::KwMut && self.nth(1) == T::KwSelfValue {
                self.pos += 1;
            }
            // optional name: `x: T` or `_: T`
            if matches!(self.kind(), T::Ident | T::RawIdent | T::KwSelfValue) && self.nth(1) == T::Colon {
                self.pos += 2;
            }
            params.push(self.ty_plus()?);
            if !self.eat(T::Comma) {
                break;
            }
        }
        self.expect(T::CloseParen)?;
        let ret = if self.eat(T::RArrow) { Some(self.ty()?) } else { None };
        let params = self.ast.push_list(params);
        Ok(Ty::Fn(self.ast.push_fn_ptr(FnPtr { hrtb, unsafe_, abi: OptAbi::from(abi), params, ret: OptTyId::from(ret), variadic })))
    }

    // ------------------------------------------------------------ patterns

    pub fn pat_top(&mut self) -> PResult<PatId> {
        self.eat_or();
        let first = self.pat_no_or()?;
        if self.kind() != T::Or {
            return Ok(first);
        }
        let mut v = vec![first];
        while self.kind() == T::Or {
            self.pos += 1;
            v.push(self.pat_no_or()?);
        }
        let v = self.ast.push_list(v);
        Ok(self.mk_pat(Pat::Or(v)))
    }

    fn pat_range_end_start(&self) -> bool {
        matches!(
            self.kind(),
            T::Int | T::Float | T::Char | T::Byte | T::Minus | T::Ident | T::RawIdent | T::PathSep | T::KwSelfType | T::Lt | T::KwCrate | T::KwSuper | T::KwSelfValue
        )
    }

    fn pat_range_end(&mut self) -> PResult<ExprId> {
        let lo = self.lo();
        if self.eat(T::Minus) {
            let e = self.lit_expr()?;
            return Ok(self.mk_expr(ExprKind::Unary(UnOp::Neg, e), lo));
        }
        if matches!(self.kind(), T::Int | T::Float | T::Char | T::Byte) {
            return self.lit_expr();
        }
        let p = self.path(true)?;
        Ok(self.mk_expr(ExprKind::Path(p), lo))
    }

    fn maybe_range_pat(&mut self, start: ExprId) -> PResult<Option<Pat>> {
        match self.kind() {
            T::DotDotEq | T::DotDotDot => {
                // rustc_parse: `...` is a hard error in range patterns from edition 2021 (the edition of the written token)
                if self.kind() == T::DotDotDot && self.edition >= 2021 && (self.toks.lo_at(self.pos) as usize) < self.src.len() {
                    return self.err("E0783: `...` range patterns are deprecated");
                }
                let dots = self.kind() == T::DotDotDot;
                self.pos += 1;
                let end = self.pat_range_end()?;
                self.range_dots = dots;
                Ok(Some(Pat::Range(OptExprId::from(Some(start)), OptExprId::from(Some(end)), true)))
            }
            T::DotDot => {
                self.pos += 1;
                if self.pat_range_end_start() {
                    let end = self.pat_range_end()?;
                    self.range_dots = false;
                    Ok(Some(Pat::Range(OptExprId::from(Some(start)), OptExprId::from(Some(end)), false)))
                } else {
                    self.range_dots = false;
                    Ok(Some(Pat::Range(OptExprId::from(Some(start)), OptExprId::NONE, false)))
                }
            }
            _ => Ok(None),
        }
    }

    /// rustc_ast_passes `check_expr_within_pat`: a pattern that is an `$e:expr` fragment is a literal
    /// (or a negated one); any other expression is "arbitrary" (a path, a call, an or-expression ..).
    fn expr_fragment_pat(&self) -> PResult<()> {
        let t = self.tok();
        // (only the text of a macro_rules! expansion has fragments)
        if !self.rules_exp.floor(t.lo).is_some_and(|(_, r)| t.lo < r.1) { return Ok(()); }
        let lit = |k: T| matches!(k, T::Int | T::Float | T::Str | T::ByteStr | T::CStr | T::RawStr | T::Char | T::Byte | T::KwTrue | T::KwFalse);
        let bad = match self.meta_frags.get(&{ t.lo }) {
            Some(&"expr") => !(lit(t.kind) || (t.kind == T::Minus && lit(self.nth(1)))),
            _ if t.kind == T::OpenParen && crate::macros::uses::recording()
                && self.synth_parens.contains(&{ t.lo }) => {
                // the transcription's parentheses around an expression fragment of several tokens
                let close = self.tok_close_of(self.pos, self.toks.len());
                match close {
                    Some(c) => !((c == self.pos + 2 && lit(self.nth(1))) || (c == self.pos + 3 && self.nth(1) == T::Minus && lit(self.nth(2)))),
                    None => false,
                }
            }
            _ => false,
        };
        if bad && self.cfg_out == 0 {
            return Err(PErr { pos: t.lo, msg: "arbitrary expressions aren't allowed in patterns".into() });
        }
        Ok(())
    }

    pub fn pat_no_or(&mut self) -> PResult<PatId> {
        if self.at_stmt_frag() { return self.stmt_frag_err("pattern"); }
        if self.exp_depth > 0 && (!self.meta_frags.is_empty() || self.kind() == T::OpenParen) {
            self.expr_fragment_pat()?;
        }
        let p = match self.kind() {
            T::Ident if self.is_word(0, b"_") => {
                self.pos += 1;
                Pat::Wild
            }
            T::DotDot => {
                self.pos += 1;
                // `..X` / `..-7` / `..'a'`: a half-open range pattern (exclusive end) when an end follows
                if self.pat_range_end_start() {
                    let end = self.pat_range_end()?;
                    self.range_dots = false;
                    Pat::Range(OptExprId::NONE, OptExprId::from(Some(end)), false)
                } else {
                    Pat::Rest
                }
            }
            T::DotDotEq => {
                self.pos += 1;
                let end = self.pat_range_end()?;
                self.range_dots = false;
                Pat::Range(OptExprId::NONE, OptExprId::from(Some(end)), true)
            }
            T::And | T::AndAnd => {
                self.eat_amp();
                let m = self.eat(T::KwMut);
                let inner_lo = self.tok().lo;
                let inner = self.pat_no_or()?;
                // rustc_parse `ban_pat_range_if_ambiguous`: `&a..=b` is `&(a..=b)`, written without parentheses
                if matches!(self.ast.pat(inner), Pat::Range(..)) && !self.range_dots && (inner_lo as usize) < self.src.len() {
                    return Err(PErr { pos: inner_lo, msg: "the range pattern here has ambiguous interpretation".into() });
                }
                Pat::Ref(m, inner)
            }
            T::OpenParen => {
                self.pos += 1;
                let mut v = Vec::new();
                let mut trailing = false;
                while self.kind() != T::CloseParen {
                    v.push(self.pat_top()?);
                    trailing = false;
                    if !self.eat(T::Comma) {
                        break;
                    }
                    trailing = true;
                }
                self.expect(T::CloseParen)?;
                // rustc parse_pat_tuple_or_parens: `(..)` is a tuple pattern (a lone rest pattern)
                if v.len() == 1 && !trailing && !matches!(self.ast.pat(v[0]), Pat::Rest) {
                    Pat::Paren(v[0])
                } else {
                    Pat::Tuple(self.ast.push_list(v))
                }
            }
            T::OpenBracket => {
                self.pos += 1;
                let mut v = Vec::new();
                while self.kind() != T::CloseBracket {
                    v.push(self.pat_top()?);
                    if !self.eat(T::Comma) {
                        break;
                    }
                }
                self.expect(T::CloseBracket)?;
                Pat::Slice(self.ast.push_list(v))
            }
            T::KwRef | T::KwMut => {
                let by_ref = self.eat(T::KwRef);
                let mutbl = self.eat(T::KwMut);
                let name = self.ident_tok_or_self()?;
                let sub = if self.eat(T::At) { Some(self.pat_no_or()?) } else { None };
                Pat::Ident { by_ref, mutbl, name, sub: OptPatId::from(sub) }
            }
            T::KwBox => {
                self.pos += 1;
                Pat::Box(self.pat_no_or()?)
            }
            T::Int | T::Float | T::Str | T::ByteStr | T::CStr | T::RawStr | T::Char | T::Byte | T::KwTrue | T::KwFalse | T::Minus => {
                let lo = self.lo();
                let e = if self.eat(T::Minus) {
                    let l = self.lit_expr()?;
                    self.mk_expr(ExprKind::Unary(UnOp::Neg, l), lo)
                } else {
                    self.lit_expr()?
                };
                match self.maybe_range_pat(e)? {
                    Some(p) => p,
                    None => Pat::Lit(e),
                }
            }
            T::Ident | T::RawIdent | T::PathSep | T::Lt | T::Shl | T::KwSelfType | T::KwSelfValue | T::KwSuper | T::KwCrate => {
                if self.mac_ahead() {
                    let mlo = self.lo();
                    let path = self.path(true)?;
                    self.expect(T::Not)?;
                    let (delim, toks) = self.delim_tt()?;
                    if let Some(def) = self.rules_macro(&path) {
                        let start = self.expand_call(&def, toks, mlo)?;
                        return self.in_expansion(start, |p| p.pat_top());
                    }
                    let args = self.mac_args(&path, toks);
                    { let m = self.ast.push_row(MacCall { path, delim, toks, args }); Pat::Mac(m) }
                } else {
                    let lo = self.lo();
                    // rustc_parse parser/pat.rs: can_be_ident_pat excludes path metavariables.
                    let simple = self.frags_at(self.tok().lo) & PATH_START == 0
                        && matches!(self.kind(), T::Ident | T::RawIdent) && !matches!(self.nth(1), T::PathSep | T::OpenParen | T::OpenBrace);
                    if simple && !matches!(self.nth(1), T::DotDot | T::DotDotEq | T::DotDotDot) {
                        let name = self.ident_tok()?;
                        let sub = if self.eat(T::At) { Some(self.pat_no_or()?) } else { None };
                        Pat::Ident { by_ref: false, mutbl: false, name, sub: OptPatId::from(sub) }
                    } else {
                        let path = self.path(true)?;
                        match self.kind() {
                            T::OpenParen => {
                                self.pos += 1;
                                let mut v = Vec::new();
                                while self.kind() != T::CloseParen {
                                    v.push(self.pat_top()?);
                                    if !self.eat(T::Comma) {
                                        break;
                                    }
                                }
                                self.expect(T::CloseParen)?;
                                let fields = self.ast.push_list(v);
                                Pat::TupleStruct(self.ast.push_row(TupleStructPatRow { path, fields }))
                            }
                            T::OpenBrace => self.struct_pat(path)?,
                            T::DotDot | T::DotDotEq | T::DotDotDot => {
                                let e = self.mk_expr(ExprKind::Path(path), lo);
                                self.maybe_range_pat(e)?.unwrap()
                            }
                            _ => Pat::Path(path),
                        }
                    }
                }
            }
            _ => return self.err("expected pattern"),
        };
        Ok(self.mk_pat(p))
    }

    fn ident_tok_or_self(&mut self) -> PResult<Ident> {
        if self.kind() == T::KwSelfValue {
            let t = self.bump();
            return Ok(Ident { lo: t.lo, hi: t.hi });
        }
        self.ident_tok()
    }

    fn struct_pat(&mut self, path: Path) -> PResult<Pat> {
        self.expect(T::OpenBrace)?;
        let mut fields = Vec::new();
        let mut rest = false;
        while self.kind() != T::CloseBrace {
            let attrs = self.outer_attrs()?;
            if self.cfg_out == 0 { self.non_macro_attrs(&attrs)?; }
            let had_attrs = !attrs.is_empty();
            let attrs = self.ast.push_list(attrs);
            if self.kind() == T::DotDot && had_attrs {
                // rustc parse_pat_fields: the `..` rest takes no attributes
                return self.err("expected identifier, found `..`");
            }
            if self.eat(T::DotDot) {
                rest = true;
                break;
            }
            if (self.is_ident() || self.kind() == T::Int) && self.nth(1) == T::Colon {
                let t = self.bump();
                self.pos += 1;
                let pat = self.pat_top()?;
                fields.push(FieldPat::new(attrs, Ident { lo: t.lo, hi: t.hi }, pat, false));
            } else {
                let is_box = self.eat(T::KwBox);
                let by_ref = self.eat(T::KwRef);
                let mutbl = self.eat(T::KwMut);
                let name = self.ident_tok()?;
                let mut pat = self.mk_pat(Pat::Ident { by_ref, mutbl, name, sub: OptPatId::NONE });
                if is_box {
                    pat = self.mk_pat(Pat::Box(pat));
                }
                fields.push(FieldPat::new(attrs, name, pat, true));
            }
            if !self.eat(T::Comma) {
                break;
            }
        }
        self.expect(T::CloseBrace)?;
        let fields = self.ast.push_list(fields);
        Ok(Pat::Struct(self.ast.push_row(StructPatRow::new(rest, path, fields))))
    }

    // ------------------------------------------------------------ blocks & statements

    pub fn block(&mut self) -> PResult<BlockId> {
        let lo = self.lo();
        self.expect(T::OpenBrace)?;
        // items generated before the block (a signature's anonymous array-length consts) belong
        // to the enclosing item list, not to the block's statements
        let outer_items = std::mem::take(&mut self.extra_items);
        let outer_assoc = std::mem::replace(&mut self.in_assoc, 0);
        let outer_in_trait = std::mem::replace(&mut self.in_trait, false);
        let scope_depth = self.scope_stack.len();
        self.push_rules_scope();
        let mut attrs = Vec::new();
        self.inner_attrs(&mut attrs)?;
        let mut stmts = Vec::new();
        while self.kind() != T::CloseBrace {
            if self.kind() == T::Eof {
                return self.err("unexpected end of file in block");
            }
            self.block_stmts_step(&mut stmts)?;
        }
        if self.doc_before() {
            return self.err("E0585: found a documentation comment that doesn't document anything");
        }
        for id in std::mem::take(&mut self.extra_items) {
            stmts.insert(0, Stmt::Item(id));
        }
        self.extra_items = outer_items;
        self.in_assoc = outer_assoc;
        self.in_trait = outer_in_trait;
        self.scope_stack.truncate(scope_depth);
        self.pos += 1;
        let stmts = self.ast.push_list(stmts);
        let attrs = self.ast.push_list(attrs);
        Ok(self.ast.push_block(attrs, stmts, lo, self.prev_hi()))
    }

    fn stmt(&mut self, interpolated: bool) -> PResult<Stmt> {
        if self.kind() == T::Semi && self.doc_before() {
            return self.err("E0585: found a documentation comment that doesn't document anything");
        }
        if self.eat(T::Semi) {
            return Ok(Stmt::Empty);
        }
        let item_tok = self.pos;
        let pend0 = self.pending_shape.len();
        let mut attrs = self.outer_attrs()?;
        let active = attrs.is_empty() || self.cfg_active(&attrs);
        if !active && self.at_item_start() {
            self.parse_cfg_out(attrs)?;
            self.pending_shape.truncate(pend0);
            return Ok(Stmt::Empty);
        }
        if active && !self.pending_shape.is_empty() { self.check_pending_attrs()?; }
        if active && self.at_item_start() && self.macros.is_some() && self.cfg_out == 0 {
            let mut hints = Vec::new();
            if let Some((k, entry)) = crate::builtins::attr_macro_at(self, &attrs, &mut hints) {
                let head = self.pos;
                self.parse_cfg_out(attrs.clone())?;
                let x = crate::builtins::expand_attr_macro(self, &attrs, k, &entry, item_tok, head, self.pos).map_err(|(pos, msg)| PErr { pos, msg })?;
                self.append_origins(&x, self.toks.lo_at(item_tok));
                let start = self.expand_toks(&x.text, &x.toks, self.toks.lo_at(item_tok));
                let outer = std::mem::take(&mut self.extra_items);
                let items = self.in_expansion(start, |p| p.items_until(T::Eof));
                self.extra_items = outer;
                self.extra_items.extend(items?);
                return Ok(Stmt::Empty);
            }
            crate::item_hints::mark(self, &mut attrs, &hints)?;
        }
        self.normalize_builtin_test_attrs(&mut attrs);
        let s = self.with_cfg_active(active, pend0, |p| p.stmt_after_attrs(attrs.clone(), interpolated))?;
        if matches!(s, Stmt::Item(_)) {
            if !active {
                self.pending_shape.truncate(pend0);
                return Ok(Stmt::Empty);
            }
            let items = self.hosted_derives(&attrs, item_tok)?;
            self.extra_items.extend(items);
        }
        if let Stmt::Expr(semi, e) = s {
            if !attrs.is_empty() {
                // kept for cfg stripping at load
                let attrs = self.ast.push_list(attrs);
                let r = self.ast.push_row(AttrsStmt::new(attrs, e, semi));
                return Ok(Stmt::Attrs(r));
            }
        }
        Ok(s)
    }

    /// Interpolated statements already carry their boundary, including a let without `;`.
    fn stmt_after_attrs(&mut self, attrs: Vec<Attr>, interpolated: bool) -> PResult<Stmt> {
        // `super let`: only the expansion of a built-in formatting macro writes one (rustc's
        // format_args! lowering); in written code it stays unstable syntax rustc gates
        let super_ = self.builtin_exp > 0 && self.kind() == T::KwSuper && self.nth(1) == T::KwLet;
        if super_ {
            self.pos += 1;
        }
        if self.kind() == T::KwLet {
            self.pos += 1;
            let pat = self.pat_top()?;
            let ty = if self.eat(T::Colon) { Some(self.ty()?) } else { None };
            let (init, else_) = if self.eat(T::Eq) {
                let e = self.expr()?;
                // rustc_parse `parse_local_mk`: the initializer of a `let .. else` does not end in `}`
                if self.kind() == T::KwElse && self.pos > 0 && self.toks.kind_at(self.pos - 1) == T::CloseBrace {
                    return self.err("right curly brace `}` before `else` in a `let...else` statement not allowed");
                }
                // check_let_else_init_bool_expr: a lazy boolean operator is not the whole initializer
                if self.kind() == T::KwElse {
                    if let ExprKind::Binary(op @ (BinOp::And | BinOp::Or), ..) = self.ast.expr(e).kind() {
                        return self.err(if op == BinOp::And { "a `&&` expression cannot be directly assigned in `let...else`" } else { "a `||` expression cannot be directly assigned in `let...else`" });
                    }
                }
                let el = if self.eat(T::KwElse) { Some(self.block()?) } else { None };
                (Some(e), el)
            } else {
                (None, None)
            };
            // a `$s:stmt` fragment forwarded into a block is a whole statement, its `;` not part of it
            if !interpolated {
                self.expect(T::Semi)?;
            }
            let attrs = self.ast.push_list(attrs);
            let r = self.ast.push_row(LetStmt::new(attrs, pat, OptTyId::from(ty), OptExprId::from(init), OptBlockId::from(else_), super_));
            return Ok(Stmt::Let(r));
        }
        if self.at_item_start() {
            if let Some(id) = self.item(attrs.clone())? {
                return Ok(Stmt::Item(id));
            }
        }
        if self.kind() == T::CloseBrace && !attrs.is_empty() {
            return self.err("attributes without statement");
        }
        if !attrs.is_empty() { self.closure_attrs(&attrs)?; }
        let lo = self.lo();
        // statement-level brace macro (`m! { }` ends the statement) or `$p:path!(..)`
        // (rustc_parse stmt.rs: parse_stmt_without_recovery parses StmtKind::MacCall before
        // parse_expr_bottom, where MetaVarKind::Path does not extend to `!`).
        if self.mac_ahead() {
            let path_frag = self.frags_at(self.tok().lo) & PATH_START != 0;
            let save = self.pos;
            let path = self.path(true)?;
            self.expect(T::Not)?;
            let brace = self.kind() == T::OpenBrace;
            if brace || (path_frag && matches!(self.kind(), T::OpenParen | T::OpenBracket)) {
                let (delim, toks) = self.delim_tt()?;
                let e = if let Some(def) = self.rules_macro(&path) {
                    self.include_as_expr = true;
                    self.cfg_select_rest.borrow_mut().clear();
                    let start = self.expand_call(&def, toks, lo);
                    self.include_as_expr = false;
                    let start = start?;
                    let rest = std::mem::take(&mut *self.cfg_select_rest.borrow_mut());
                    let include = def.builtin < crate::builtins::HOSTED && crate::builtins::from_id(def.builtin) == crate::builtins::Builtin::Include;
                    let e = self.in_expansion(start, |p| {
                        let e = p.expr()?;
                        if include { p.incomplete_include_check(); p.skip_to_eof(); }
                        p.eat(T::Semi);
                        Ok(e)
                    })?;
                    self.parse_cfg_select_rest(rest, 0)?;
                    e
                } else if let Some(e) = self.builtin_mac_expr(&path, toks, lo)? {
                    e
                } else {
                    let args = self.mac_args(&path, toks);
                    let m = self.ast.push_row(MacCall { path, delim, toks, args });
                    self.mk_expr(ExprKind::Mac(m), lo)
                };
                if !brace {
                    let e = self.postfix(e, lo)?;
                    let e = self.expr_continue(e, 0, 0, lo)?;
                    if self.eat(T::Semi) {
                        return Ok(Stmt::Expr(true, e));
                    }
                    if matches!(self.kind(), T::CloseBrace | T::Eof) {
                        return Ok(Stmt::Expr(false, e));
                    }
                    return self.err("expected `;` or `}` after expression");
                }
                if matches!(self.kind(), T::Dot | T::Question) {
                    let e = self.postfix(e, lo)?;
                    let e = self.expr_continue(e, 0, 0, lo)?;
                    let semi = self.eat(T::Semi);
                    return Ok(Stmt::Expr(semi, e));
                }
                let semi = self.eat(T::Semi);
                return Ok(Stmt::Expr(semi, e));
            }
            self.pos = save;
        }
        if self.block_like_start() {
            let e = self.primary(0)?;
            if matches!(self.kind(), T::Dot | T::Question) {
                let e = self.postfix(e, lo)?;
                let e = self.expr_continue(e, 0, 0, lo)?;
                let semi = self.eat(T::Semi);
                if !semi && !matches!(self.kind(), T::CloseBrace | T::Eof) {
                    return self.err("expected `;`");
                }
                return Ok(Stmt::Expr(semi, e));
            }
            let semi = self.eat(T::Semi);
            return Ok(Stmt::Expr(semi, e));
        }
        // rustc_parse parser/stmt.rs: parse_stmt_path_start accepts a struct
        // literal after a captured path here. In expression-fragment position
        // parse_expr_bottom returns the path alone instead.
        let e = if self.at_path_frag() {
            let path = self.path(true)?;
            let e = if self.kind() == T::OpenBrace {
                self.struct_expr(path, lo)?
            } else {
                self.mk_expr(ExprKind::Path(path), lo)
            };
            let e = self.postfix(e, lo)?;
            self.expr_continue(e, 0, 0, lo)?
        } else {
            self.expr()?
        };
        if self.eat(T::Semi) {
            return Ok(Stmt::Expr(true, e));
        }
        if matches!(self.kind(), T::CloseBrace | T::Eof) {
            return Ok(Stmt::Expr(false, e));
        }
        self.err("expected `;` or `}` after expression")
    }

    fn block_like_start(&self) -> bool {
        match self.kind() {
            T::OpenBrace | T::KwIf | T::KwMatch | T::KwLoop | T::KwWhile | T::KwFor => true,
            T::KwUnsafe => self.nth(1) == T::OpenBrace,
            T::KwConst => self.nth(1) == T::OpenBrace,
            T::KwTry => self.nth(1) == T::OpenBrace,
            T::KwAsync => self.nth(1) == T::OpenBrace || (self.nth(1) == T::KwMove && self.nth(2) == T::OpenBrace),
            T::Lifetime => self.nth(1) == T::Colon,
            _ => false,
        }
    }

    // ------------------------------------------------------------ expressions

    pub fn expr(&mut self) -> PResult<ExprId> {
        self.expr_bp(0, 0)
    }
    fn expr_ns(&mut self) -> PResult<ExprId> {
        self.expr_bp(0, NO_STRUCT)
    }
    /// A match guard (rustc parse_match_guard_condition: chains always allowed)
    fn guard_expr(&mut self) -> PResult<ExprId> {
        let g = self.expr_bp(0, ALLOW_LET)?;
        self.cond_check(g, false)?;
        Ok(g)
    }
    /// An `if`/`while` condition (rustc parse_expr_cond)
    fn expr_cond(&mut self) -> PResult<ExprId> {
        self.expr_bp(0, NO_STRUCT | ALLOW_LET)
    }

    fn can_begin_expr(&self, r: u8) -> bool {
        match self.kind() {
            T::OpenBrace => r & NO_STRUCT == 0,
            T::Ident | T::RawIdent | T::Lifetime | T::Int | T::Float | T::Str | T::ByteStr | T::CStr | T::RawStr | T::Char
            | T::Byte | T::OpenParen | T::OpenBracket | T::Or | T::OrOr | T::Not | T::Minus | T::Star | T::And
            | T::AndAnd | T::DotDot | T::DotDotEq | T::Lt | T::Shl | T::PathSep | T::Pound | T::KwIf | T::KwMatch
            | T::KwLoop | T::KwWhile | T::KwFor | T::KwUnsafe | T::KwMove | T::KwAsync | T::KwReturn | T::KwBreak
            | T::KwContinue | T::KwLet | T::KwConst | T::KwSelfValue | T::KwSelfType | T::KwSuper | T::KwCrate
            | T::KwTrue | T::KwFalse | T::KwBox | T::KwYield | T::KwStatic => true,
            _ => false,
        }
    }

    fn expr_bp(&mut self, min: u8, r: u8) -> PResult<ExprId> {
        let lo = self.lo();
        // attributes on expressions
        if self.kind() != T::Pound {
            self.expn_attrs_ungated = false;
        } else {
            let at = self.tok().lo;
            // (rustc gates these when the expression is configured, not while a macro fragment is matched)
            let real = self.macros.is_some();
            let ungated = std::mem::take(&mut self.expn_attrs_ungated);
            let attrs = self.outer_attrs()?;
            if !attrs.is_empty() && real && !ungated { self.ast.push_gated_syntax("stmt_expr_attributes", at); }
            // rustc_expand expand.rs (InvocationCollectorNode for P<Expr>, expand_cfg_false): only a
            // statement or a list element (`list_elem`) can be configured away; anywhere else a false
            // `#[cfg]` is RemoveExprNotSupported at the attribute
            if real && !attrs.is_empty() && !self.cfg_present(&attrs) {
                let a = attrs.iter().find(|a| a.toks.lo >= 2 && !self.cfg_present(std::slice::from_ref(*a))).unwrap_or(&attrs[0]);
                let pos = if a.toks.lo >= 2 { self.toks.lo_at(a.toks.lo as usize - 2) } else { at };
                return Err(PErr { pos, msg: "removing an expression is not supported in this position".to_string() });
            }
            self.closure_attrs(&attrs)?;
        }
        let lhs = self.unary(r)?;
        self.expr_continue(lhs, min, r, lo)
    }

    fn expr_continue(&mut self, mut lhs: ExprId, min: u8, r: u8, lo: u32) -> PResult<ExprId> {
        loop {
            let k = self.kind();
            let (prec, op) = match k {
                T::Eq => (P_ASSIGN, None),
                T::PlusEq => (P_ASSIGN, Some(BinOp::Add)),
                T::MinusEq => (P_ASSIGN, Some(BinOp::Sub)),
                T::StarEq => (P_ASSIGN, Some(BinOp::Mul)),
                T::SlashEq => (P_ASSIGN, Some(BinOp::Div)),
                T::PercentEq => (P_ASSIGN, Some(BinOp::Rem)),
                T::CaretEq => (P_ASSIGN, Some(BinOp::BitXor)),
                T::AndEq => (P_ASSIGN, Some(BinOp::BitAnd)),
                T::OrEq => (P_ASSIGN, Some(BinOp::BitOr)),
                T::ShlEq => (P_ASSIGN, Some(BinOp::Shl)),
                T::ShrEq => (P_ASSIGN, Some(BinOp::Shr)),
                T::DotDot | T::DotDotEq => (P_RANGE, None),
                T::OrOr => (P_OROR, Some(BinOp::Or)),
                T::AndAnd => (P_ANDAND, Some(BinOp::And)),
                T::EqEq => (P_CMP, Some(BinOp::Eq)),
                T::Ne => (P_CMP, Some(BinOp::Ne)),
                T::Lt => (P_CMP, Some(BinOp::Lt)),
                T::Le => (P_CMP, Some(BinOp::Le)),
                T::Gt => (P_CMP, Some(BinOp::Gt)),
                T::Ge => (P_CMP, Some(BinOp::Ge)),
                T::Or => (P_BOR, Some(BinOp::BitOr)),
                T::Caret => (P_BXOR, Some(BinOp::BitXor)),
                T::And => (P_BAND, Some(BinOp::BitAnd)),
                T::Shl => (P_SHIFT, Some(BinOp::Shl)),
                T::Shr => (P_SHIFT, Some(BinOp::Shr)),
                T::Plus => (P_ADD, Some(BinOp::Add)),
                T::Minus => (P_ADD, Some(BinOp::Sub)),
                T::Star => (P_MUL, Some(BinOp::Mul)),
                T::Slash => (P_MUL, Some(BinOp::Div)),
                T::Percent => (P_MUL, Some(BinOp::Rem)),
                T::KwAs => (P_AS, None),
                _ => break,
            };
            if prec < min {
                break;
            }
            self.pos += 1;
            if prec == P_ASSIGN {
                let rhs = self.expr_bp(P_ASSIGN, r)?;
                lhs = match op {
                    None => self.mk_expr(ExprKind::Assign(lhs, rhs), lo),
                    Some(o) => self.mk_expr(ExprKind::AssignOp(o, lhs, rhs), lo),
                };
            } else if prec == P_RANGE {
                let incl = k == T::DotDotEq;
                // ranges do not chain (`1..2..3`)
                if matches!(self.ast.expr(lhs).kind(), ExprKind::Range(..)) {
                    self.pos -= 1;
                    return self.err("expected one of `.`, `;`, `?`, `else`, or an operator, found `..`");
                }
                let rhs = if self.can_begin_expr(r) { Some(self.expr_bp(P_RANGE + 1, r)?) } else { None };
                if incl && rhs.is_none() {
                    return self.err("E0586: inclusive range with no end");
                }
                lhs = self.mk_expr(ExprKind::Range(OptExprId::from(Some(lhs)), OptExprId::from(rhs), incl), lo);
            } else if prec == P_AS {
                let ty = self.ty()?;
                lhs = self.mk_expr(ExprKind::Cast(lhs, ty), lo);
            } else {
                let rhs = self.expr_bp(prec + 1, r)?;
                lhs = self.mk_expr(ExprKind::Binary(op.unwrap(), lhs, rhs), lo);
            }
        }
        Ok(lhs)
    }

    /// rustc_parse `CondChecker`: after an `if`/`while` condition (edition-dependent chains) or a
    /// match guard (chains always allowed), a `let` reachable only through `&&` is a chain; one
    /// below any other operator is forbidden.
    fn cond_check(&self, e: ExprId, edition_dependent: bool) -> PResult<()> {
        // cheap exit: the condition holds no `let` operator position at all
        if !matches!(self.ast.expr(e).kind(), ExprKind::Let(..) | ExprKind::Binary(..) | ExprKind::Paren(..) | ExprKind::Unary(..) | ExprKind::AddrOf(..)
            | ExprKind::Range(..) | ExprKind::Cast(..) | ExprKind::Assign(..) | ExprKind::AssignOp(..) | ExprKind::Field(..) | ExprKind::TupleField(..)
            | ExprKind::Try(..) | ExprKind::Await(..) | ExprKind::Index(..) | ExprKind::Call(..) | ExprKind::MethodCall(..) | ExprKind::Tuple(..))
        {
            return Ok(());
        }
        self.cond_visit(e, 0, 1, edition_dependent)
    }

    // forbid: 0 none, 1 `||`, 2 parentheses, 3 anything else
    fn cond_visit(&self, e: ExprId, forbid: u8, depth: u32, ed: bool) -> PResult<()> {
        let x = *self.ast.expr(e);
        let walk = |s: &Self, f: u8, kids: &[ExprId]| -> PResult<()> {
            for &k in kids {
                s.cond_visit(k, f, depth + 1, ed)?;
            }
            Ok(())
        };
        match x.kind() {
            ExprKind::Let(..) => {
                if forbid == 1 {
                    return Err(PErr { pos: x.lo, msg: "`||` operators are not supported in let chain conditions".into() });
                }
                if forbid != 0 {
                    return Err(PErr { pos: x.lo, msg: "expected expression, found `let` statement".into() });
                }
                // the edition of the code concerned; text a macro expanded has none known here
                if depth > 1 && ed && self.edition < 2024 && (x.lo as usize) < self.src.len() {
                    return Err(PErr { pos: x.lo, msg: "let chains are only allowed in Rust 2024 or later".into() });
                }
                Ok(())
            }
            ExprKind::Binary(BinOp::And, a, b) => walk(self, forbid, &[a, b]),
            ExprKind::Binary(BinOp::Or, a, b) if forbid == 0 || forbid == 1 => walk(self, 1, &[a, b]),
            ExprKind::Paren(a) if forbid == 0 || forbid == 2 => walk(self, 2, &[a]),
            ExprKind::Assign(a, b) | ExprKind::AssignOp(_, a, b) | ExprKind::Binary(_, a, b) | ExprKind::Index(a, b) => walk(self, 3, &[a, b]),
            ExprKind::Unary(_, a) | ExprKind::Await(a) | ExprKind::Try(a) | ExprKind::AddrOf(_, _, a) | ExprKind::Field(a, _)
            | ExprKind::TupleField(a, _) | ExprKind::Paren(a) | ExprKind::Cast(a, _) | ExprKind::MethodCall(a, _) | ExprKind::Call(a, _) => walk(self, 3, &[a]),
            ExprKind::Range(a, b, _) => {
                let kids: Vec<ExprId> = a.get().into_iter().chain(b.get()).collect();
                walk(self, 3, &kids)
            }
            ExprKind::Tuple(l) => {
                let kids: Vec<ExprId> = self.ast.list(l).to_vec();
                walk(self, 3, &kids)
            }
            _ => Ok(()),
        }
    }

    /// The operand of a prefix operator: a unary expression or a prefix range (`&..0`, `-..`;
    /// rustc `parse_expr_prefix_common`).
    fn operand(&mut self, r: u8) -> PResult<ExprId> {
        if matches!(self.kind(), T::DotDot | T::DotDotEq) {
            let lo = self.lo();
            let incl = self.bump().kind == T::DotDotEq;
            let rhs = if self.can_begin_expr(r) { Some(self.expr_bp(P_RANGE + 1, r)?) } else { None };
            return Ok(self.mk_expr(ExprKind::Range(OptExprId::NONE, OptExprId::from(rhs), incl), lo));
        }
        self.unary(r)
    }

    fn unary(&mut self, r: u8) -> PResult<ExprId> {
        let lo = self.lo();
        // rustc_parse parser/mod.rs: maybe_recover_from_interpolated_ty_qpath
        // diagnoses `$t::f`; a type fragment needs `<$t>::f` in an expression.
        if self.frags_at(self.tok().lo) & TY_START != 0 {
            return self.err("expected expression, found type metavariable");
        }
        match self.kind() {
            T::Minus => {
                self.pos += 1;
                let e = self.operand(r)?;
                Ok(self.mk_expr(ExprKind::Unary(UnOp::Neg, e), lo))
            }
            T::Not => {
                self.pos += 1;
                let e = self.operand(r)?;
                Ok(self.mk_expr(ExprKind::Unary(UnOp::Not, e), lo))
            }
            T::Star => {
                self.pos += 1;
                let e = self.operand(r)?;
                Ok(self.mk_expr(ExprKind::Unary(UnOp::Deref, e), lo))
            }
            T::And | T::AndAnd => {
                self.eat_amp();
                let mut raw = false;
                let m;
                if self.is_word(0, b"raw") && matches!(self.nth(1), T::KwConst | T::KwMut) {
                    self.pos += 1;
                    raw = true;
                    m = self.bump().kind == T::KwMut;
                } else {
                    m = self.eat(T::KwMut);
                }
                let e = self.operand(r)?;
                Ok(self.mk_expr(ExprKind::AddrOf(raw, m, e), lo))
            }
            T::KwBox => {
                self.pos += 1;
                let e = self.operand(r)?;
                Ok(self.mk_expr(ExprKind::Box(e), lo))
            }
            // a prefix range is an operand wherever one can begin (rustc parse_expr_bottom:
            // `&..0`, `-..`), its end an expression above the range precedence
            T::DotDot | T::DotDotEq => {
                let incl = self.bump().kind == T::DotDotEq;
                let rhs = if self.can_begin_expr(r) { Some(self.expr_bp(P_RANGE + 1, r)?) } else { None };
                if incl && rhs.is_none() {
                    return self.err("E0586: inclusive range with no end");
                }
                Ok(self.mk_expr(ExprKind::Range(OptExprId::NONE, OptExprId::from(rhs), incl), lo))
            }
            _ => {
                let e = self.primary(r)?;
                self.postfix(e, lo)
            }
        }
    }

    /// rustc `parse_dot_suffix_expr`: the token after `expr.`; the flag says a float ended in
    /// the next access's dot (`foo.1.`), so another suffix follows at once.
    fn dot_suffix(&mut self, mut e: ExprId, lo: u32) -> PResult<(ExprId, bool)> {
        // an interpolated `$e:expr` / `$l:literal` is no field name (rustc parse_dot_suffix_expr)
        if !self.meta_frags.is_empty() && matches!(self.kind(), T::Int | T::Float) {
            if let Some(k) = self.meta_frags.get(&{ self.tok().lo }) {
                return self.err(&format!("unexpected token: `{k}` metavariable"));
            }
        }
        match self.kind() {
            T::KwAwait => {
                self.pos += 1;
                e = self.mk_expr(ExprKind::Await(e), lo);
            }
            T::Ident | T::RawIdent => {
                let name = self.ident_tok()?;
                let turbofish = if self.kind() == T::PathSep && matches!(self.nth(1), T::Lt | T::Shl | T::LArrow) {
                    self.pos += 1;
                    self.generic_args_angle()?
                } else {
                    GenericArgsId::NONE
                };
                if self.kind() == T::OpenParen {
                    let args = self.call_args()?;
                    let args = self.ast.push_list(args);
                    let seg = self.ast.mk_path_seg(SegKind::Ident, name, turbofish);
                    let row = self.ast.push_row(MethodCallRow { seg, args });
                    e = self.mk_expr(ExprKind::MethodCall(e, row), lo);
                } else {
                    e = self.mk_expr(ExprKind::Field(e, name), lo);
                }
            }
            T::Int => {
                let t = self.bump();
                let n = parse_index(self.text_of(t));
                e = self.mk_expr(ExprKind::TupleField(e, n), lo);
            }
            T::Float => {
                // break_up_float: `1e2` | `1.` | `1.2` | `1.2e3`
                let t = self.bump();
                let s = self.text_of(t).to_vec();
                let dot = s.iter().position(|&c| c == b'.');
                match dot {
                    None => {
                        let n = parse_index(&s);
                        e = self.mk_expr(ExprKind::TupleField(e, n), lo);
                    }
                    Some(d) => {
                        let a = parse_index(&s[..d]);
                        e = self.mk_expr(ExprKind::TupleField(e, a), lo);
                        if d + 1 < s.len() {
                            let b = parse_index(&s[d + 1..]);
                            e = self.mk_expr(ExprKind::TupleField(e, b), lo);
                        } else {
                            return Ok((e, true));
                        }
                    }
                }
            }
            _ => return self.err("expected field or method"),
        }
        Ok((e, false))
    }

    fn postfix(&mut self, mut e: ExprId, lo: u32) -> PResult<ExprId> {
        loop {
            match self.kind() {
                T::Question => {
                    self.pos += 1;
                    e = self.mk_expr(ExprKind::Try(e), lo);
                }
                T::Dot => {
                    self.pos += 1;
                    // `foo.1.` leaves the access's own dot behind: the next token is the next field
                    loop {
                        let (ne, trailing) = self.dot_suffix(e, lo)?;
                        e = ne;
                        if !trailing {
                            break;
                        }
                    }
                }
                // a transcription's parentheses around an expression fragment are its invisible
                // delimiters: an operand, never call arguments (rustc keeps the fragment opaque)
                T::OpenParen if self.synth_parens.contains(&{ self.tok().lo }) => break,
                T::OpenParen => {
                    let args = self.call_args()?;
                    let args = self.ast.push_list(args);
                    e = self.mk_expr(ExprKind::Call(e, args), lo);
                }
                T::OpenBracket => {
                    self.pos += 1;
                    let i = self.expr()?;
                    self.expect(T::CloseBracket)?;
                    e = self.mk_expr(ExprKind::Index(e, i), lo);
                }
                _ => break,
            }
        }
        Ok(e)
    }

    fn call_args(&mut self) -> PResult<Vec<ExprId>> {
        self.expect(T::OpenParen)?;
        let mut v = Vec::new();
        while self.kind() != T::CloseParen {
            if let Some(e) = self.list_elem(0, false)? {
                v.push(e);
            }
            if !self.eat(T::Comma) {
                break;
            }
        }
        self.expect(T::CloseParen)?;
        Ok(v)
    }

    /// Attributes in front of a closure (rustc_attr_parsing AllowedTargets: `#[target_feature]` is not
    /// allowed on closures; `#[track_caller]` is gated).
    fn closure_attrs(&mut self, attrs: &[Attr]) -> PResult<()> {
        // rustc_builtin_macros test: `#[test]` / `#[bench]` expand only on a free function
        if self.cfg_out == 0 {
            for a in attrs {
                let (alo, ahi) = (a.toks.lo as usize, a.toks.hi as usize);
                if ahi <= alo || alo >= self.toks.len() { continue; }
                let single = ahi == alo + 1 || matches!(self.toks.kind_at(alo + 1), T::OpenParen | T::Eq);
                if single && matches!(self.tok_text(self.toks.at(alo)), b"test" | b"bench") {
                    let name = String::from_utf8_lossy(self.tok_text(self.toks.at(alo))).into_owned();
                    return Err(PErr { pos: self.toks.lo_at(alo), msg: format!("the `#[{name}]` attribute may only be used on a free function") });
                }
            }
        }
        let closure = match self.kind() {
            T::Or | T::OrOr | T::KwMove => true,
            T::KwStatic | T::KwAsync => matches!(self.nth(1), T::Or | T::OrOr | T::KwMove),
            _ => false,
        };
        if closure && self.cfg_out == 0 {
            for a in attrs {
                let (alo, ahi) = (a.toks.lo as usize, a.toks.hi as usize);
                if ahi <= alo || (self.toks.lo_at(alo) as usize) >= self.src.len() { continue; }
                let single = ahi == alo + 1 || matches!(self.toks.kind_at(alo + 1), T::OpenParen | T::Eq);
                match (single, self.tok_text(self.toks.at(alo))) {
                    (true, b"target_feature") => return Err(PErr { pos: self.toks.lo_at(alo), msg: "`#[target_feature]` attribute cannot be used on closures".into() }),
                    (true, b"track_caller") => self.ast.push_gated_syntax("closure_track_caller", self.toks.lo_at(alo)),
                    (true, b"rustc_inherit_overflow_checks") => self.closure_inherit = true,
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// An element of an array / tuple / call-argument list: None when a `#[cfg(..)]` on it is false
    /// (the element is removed; Reference expressions.md [expr.attr.restriction] and
    /// conditional-compilation.md [cfg.attr]; rustc_expand config.rs configure_expr). `paren`: the
    /// first element after a `(`, which a `)` right after it makes a parenthesized expression.
    fn list_elem(&mut self, r: u8, paren: bool) -> PResult<Option<ExprId>> {
        let pend0 = self.pending_shape.len();
        let attrs = if self.kind() == T::Pound && self.nth(1) == T::OpenBracket { self.outer_attrs()? } else { Vec::new() };
        if !attrs.is_empty() && !self.cfg_present(&attrs) {
            self.parse_stripped(|p| p.expr_bp(0, r))?;
            self.pending_shape.truncate(pend0);
            return Ok(None);
        }
        // An `$e:expr` fragment keeps the attributes it was matched with (rustc_parse nonterminal.rs
        // matches it with parse_expr_force_collect, attributes included), so a false `#[cfg]` at its
        // start removes the element it is transcribed as: `&[$($scope,)+]` over
        // `#[cfg(a)] Scope::A, #[cfg(not(a))] Scope::B`. Each transcription put the fragment in
        // invisible parentheses (one pair per macro it was forwarded through); a true `#[cfg]` is
        // left to the parenthesised expression.
        let mut depth = 0;
        while attrs.is_empty() && self.nth(depth) == T::OpenParen && self.synth_parens.contains(&{ self.toks.lo_at(self.pos + depth) }) { depth += 1; }
        if depth > 0 && self.nth(depth) == T::Pound && self.nth(depth + 1) == T::OpenBracket && self.nth(depth + 2) != T::Eof
            && matches!(self.tok_text(self.toks.at(self.pos + depth + 2)), b"cfg" | b"cfg_attr")
        {
            // the fragment is the whole element: its outermost `)` ends the element
            let end = self.tok_close_of(self.pos, self.toks.len()).filter(|&close| matches!(self.nth(close + 1 - self.pos), T::Comma | T::CloseParen | T::CloseBracket));
            if let Some(end) = end {
                let start = self.pos;
                self.pos += depth;
                let inner = self.outer_attrs()?;
                if !self.cfg_present(&inner) {
                    self.parse_stripped(|p| p.expr_bp(0, r))?;
                    if self.pos + depth == end + 1 && (0..depth).all(|i| self.nth(i) == T::CloseParen) {
                        self.pos = end + 1;
                        self.pending_shape.truncate(pend0);
                        return Ok(None);
                    }
                }
                self.pos = start;
                self.pending_shape.truncate(pend0);
            }
        }
        self.closure_attrs(&attrs)?;
        let at = self.lo();
        let outer = std::mem::replace(&mut self.list_elem_at, (at, if paren { ELEM_PAREN_FIRST } else { ELEM_LIST }));
        let e = self.expr_bp(0, r);
        self.list_elem_at = outer;
        Ok(Some(e?))
    }

    /// An element of a built-in `vec!` / `smallvec!`: rustc's expansion makes it an array's element
    /// or a call's argument (`from_elem(elem, n)`), a list element either way.
    fn mac_list_elem(&mut self) -> PResult<ExprId> {
        let at = self.lo();
        let outer = std::mem::replace(&mut self.list_elem_at, (at, ELEM_MAC_ARG));
        let e = self.expr();
        self.list_elem_at = outer;
        e
    }

    /// An element of a built-in `vec!`: None when a `#[cfg(..)]` on it is false. The `$x:expr`
    /// fragment takes the attributes along into `box_new([$($x),+])` / `from_elem($elem, $n)`,
    /// where the element is configured away as any list element is (`list_elem`; rustc_expand
    /// expand.rs filter_map_expr).
    fn vec_elem(&mut self) -> PResult<Option<ExprId>> {
        let pend0 = self.pending_shape.len();
        let attrs = if self.kind() == T::Pound && self.nth(1) == T::OpenBracket { self.outer_attrs()? } else { Vec::new() };
        if !attrs.is_empty() && !self.cfg_present(&attrs) {
            self.parse_stripped(|p| p.expr())?;
            self.pending_shape.truncate(pend0);
            return Ok(None);
        }
        self.closure_attrs(&attrs)?;
        self.mac_list_elem().map(Some)
    }

    /// rustc_parse parse_expr_block: a labeled or unsafe block, or a closure body after its return
    /// type, is written out, not a `$b:block` fragment.
    fn no_block_frag(&self) -> PResult<()> {
        if self.kind() == T::OpenBrace && self.frags_at(self.tok().lo) & BLOCK_START != 0 {
            return Err(PErr { pos: self.tok().lo, msg: "cannot use a `block` macro fragment here".to_string() });
        }
        Ok(())
    }
    fn label(&mut self) -> PResult<Option<Ident>> {
        if self.kind() == T::Lifetime && self.nth(1) == T::Colon {
            let t = self.label_tok()?;
            self.pos += 1;
            Ok(Some(t))
        } else {
            Ok(None)
        }
    }

    /// The cursor starts a forwarded `$p:path`. An expression a built-in macro spliced in
    /// (`T::Interp`, e.g. an `assert_eq!` operand) keeps its authored span, which can be such a
    /// start, but it is parsed already: it is no path syntax.
    fn at_path_frag(&self) -> bool {
        self.kind() != T::Interp && self.frags_at(self.tok().lo) & PATH_START != 0
    }

    fn primary(&mut self, r: u8) -> PResult<ExprId> {
        if self.at_stmt_frag() { return self.stmt_frag_err("expression"); }
        let lo = self.lo();
        // rustc_parse parser/expr.rs: parse_expr_bottom returns a Path expression
        // for MetaVarKind::Path; calls follow, but `{ .. }` and `::` do not extend it.
        if self.at_path_frag() {
            let path = self.path(true)?;
            return Ok(self.mk_expr(ExprKind::Path(path), lo));
        }
        // rustc parse_expr_bottom: only `let` and a parenthesised expression see ALLOW_LET
        let let_ok = r & ALLOW_LET != 0;
        let r = if matches!(self.kind(), T::KwLet | T::OpenParen) { r } else { r & !ALLOW_LET };
        match self.kind() {
            T::Interp => {
                let e = self.interp.0.map.get(&(self.pos as u32)).copied();
                self.pos += 1;
                match e {
                    Some(e) => Ok(e),
                    None => self.err("internal error: spliced expression missing"),
                }
            }
            T::Int | T::Float | T::Str | T::ByteStr | T::CStr | T::RawStr | T::Char | T::Byte | T::KwTrue | T::KwFalse => {
                self.lit_expr()
            }
            T::OpenParen => {
                self.pos += 1;
                if self.eat(T::CloseParen) {
                    return Ok(self.mk_expr(ExprKind::Tuple(List::EMPTY), lo));
                }
                let first = self.list_elem(r & ALLOW_LET, true)?;
                if let Some(f) = first {
                    if self.eat(T::CloseParen) {
                        return Ok(self.mk_expr(ExprKind::Paren(f), lo));
                    }
                }
                let mut v: Vec<ExprId> = first.into_iter().collect();
                while self.eat(T::Comma) {
                    if self.kind() == T::CloseParen {
                        break;
                    }
                    if let Some(e) = self.list_elem(r & ALLOW_LET, false)? {
                        v.push(e);
                    }
                }
                self.expect(T::CloseParen)?;
                let v = self.ast.push_list(v);
                Ok(self.mk_expr(ExprKind::Tuple(v), lo))
            }
            T::OpenBracket => {
                self.pos += 1;
                if self.eat(T::CloseBracket) {
                    return Ok(self.mk_expr(ExprKind::Array(List::EMPTY), lo));
                }
                let first = self.list_elem(0, false)?;
                if let Some(f) = first {
                    if self.eat(T::Semi) {
                        let n = self.anon_const(Self::expr)?;
                        self.expect(T::CloseBracket)?;
                        return Ok(self.mk_expr(ExprKind::Repeat(f, n), lo));
                    }
                }
                let mut v: Vec<ExprId> = first.into_iter().collect();
                while self.eat(T::Comma) {
                    if self.kind() == T::CloseBracket {
                        break;
                    }
                    if let Some(e) = self.list_elem(0, false)? {
                        v.push(e);
                    }
                }
                self.expect(T::CloseBracket)?;
                let v = self.ast.push_list(v);
                Ok(self.mk_expr(ExprKind::Array(v), lo))
            }
            T::OpenBrace => {
                let b = self.block()?;
                Ok(self.mk_expr(ExprKind::Block(b, OptIdent::NONE), lo))
            }
            T::KwUnsafe => {
                self.pos += 1;
                self.no_block_frag()?;
                let b = self.block()?;
                Ok(self.mk_expr(ExprKind::Unsafe(b), lo))
            }
            T::KwConst if self.nth(1) == T::OpenBrace => {
                self.pos += 1;
                let b = self.anon_const(Self::block)?;
                Ok(self.mk_expr(ExprKind::ConstBlock(b), lo))
            }
            // (`try` is a keyword from 2018 on; feature_gate.rs gates the block)
            T::KwTry if self.nth(1) == T::OpenBrace => {
                self.pos += 1;
                self.no_block_frag()?;
                let b = self.block()?;
                Ok(self.mk_expr(ExprKind::TryBlock(b), lo))
            }
            T::Lifetime => {
                let label = self.label()?;
                if label.is_none() {
                    return self.err("unexpected lifetime");
                }
                match self.kind() {
                    T::KwLoop => self.loop_expr(label, lo),
                    T::KwWhile => self.while_expr(label, lo),
                    T::KwFor => self.for_expr(label, lo),
                    T::OpenBrace => {
                        self.no_block_frag()?;
                        let b = self.block()?;
                        Ok(self.mk_expr(ExprKind::Block(b, OptIdent::from(label)), lo))
                    }
                    _ => self.err("expected loop or block after label"),
                }
            }
            T::KwLoop => self.loop_expr(None, lo),
            T::KwWhile => self.while_expr(None, lo),
            T::KwFor => self.for_expr(None, lo),
            T::KwIf => self.if_expr(lo),
            T::KwMatch => {
                self.pos += 1;
                let scrut = self.expr_ns()?;
                self.expect(T::OpenBrace)?;
                let mut _inner = Vec::new();
                self.inner_attrs(&mut _inner)?;
                let mut arms = Vec::new();
                while self.kind() != T::CloseBrace {
                    let pend0 = self.pending_shape.len();
                    let attrs = self.outer_attrs()?;
                    let active = self.cfg_active(&attrs);
                    if active && self.cfg_out == 0 { self.non_macro_attrs(&attrs)?; }
                    let (pat, guard, body) = self.with_cfg_active(active, pend0, |p| {
                        let pat = p.pat_top()?;
                        let guard = if p.eat(T::KwIf) { Some(p.guard_expr()?) } else { None };
                        p.expect(T::FatArrow)?;
                        let blo = p.lo();
                        let body;
                        if p.block_like_start() {
                            let e = p.primary(0)?;
                            if matches!(p.kind(), T::Dot | T::Question) {
                                let e = p.postfix(e, blo)?;
                                body = p.expr_continue(e, 0, 0, blo)?;
                                if !p.eat(T::Comma) && p.kind() != T::CloseBrace {
                                    return p.err("expected `,` after match arm");
                                }
                            } else {
                                body = e;
                                p.eat(T::Comma);
                            }
                        } else {
                            body = p.expr()?;
                            if !p.eat(T::Comma) && p.kind() != T::CloseBrace {
                                return p.err("expected `,` after match arm");
                            }
                        }
                        Ok((pat, guard, body))
                    })?;
                    let attrs = self.ast.push_list(attrs);
                    arms.push(Arm { attrs, pat, guard: OptExprId::from(guard), body });
                }
                self.pos += 1;
                let arms = self.ast.push_list(arms);
                Ok(self.mk_expr(ExprKind::Match(scrut, arms), lo))
            }
            T::KwLet => {
                if !let_ok {
                    return self.err("expected expression, found `let` statement");
                }
                self.pos += 1;
                let pat = self.pat_top()?;
                self.expect(T::Eq)?;
                let e = self.expr_bp(P_CMP, r & NO_STRUCT)?;
                Ok(self.mk_expr(ExprKind::Let(pat, e), lo))
            }
            T::KwReturn => {
                self.pos += 1;
                let e = if self.can_begin_expr(r) { Some(self.expr_bp(0, r)?) } else { None };
                Ok(self.mk_expr(ExprKind::Return(OptExprId::from(e)), lo))
            }
            T::KwYield => {
                self.pos += 1;
                let e = if self.can_begin_expr(r) { Some(self.expr_bp(0, r)?) } else { None };
                Ok(self.mk_expr(ExprKind::Yield(OptExprId::from(e)), lo))
            }
            T::KwBreak => {
                self.pos += 1;
                let label = if self.kind() == T::Lifetime {
                    Some(self.label_tok()?)
                } else {
                    None
                };
                let e = if self.can_begin_expr(r) && !(self.kind() == T::Lifetime) { Some(self.expr_bp(0, r)?) } else { None };
                Ok(self.mk_expr(ExprKind::Break(OptIdent::from(label), OptExprId::from(e)), lo))
            }
            T::KwContinue => {
                self.pos += 1;
                let label = if self.kind() == T::Lifetime {
                    Some(self.label_tok()?)
                } else {
                    None
                };
                Ok(self.mk_expr(ExprKind::Continue(OptIdent::from(label)), lo))
            }
            T::Or | T::OrOr | T::KwMove => self.closure(false, false, r, lo),
            T::KwStatic if matches!(self.nth(1), T::Or | T::OrOr | T::KwMove) => {
                self.ast.push_gated_syntax("coroutines", self.tok().lo);
                self.pos += 1;
                self.closure(false, true, r, lo)
            }
            T::KwAsync => {
                self.pos += 1;
                if self.kind() == T::OpenBrace {
                    let b = self.block()?;
                    return Ok(self.mk_expr(ExprKind::Async(crate::ast::ASYNC_PLAIN, b), lo));
                }
                if self.kind() == T::KwMove && self.nth(1) == T::OpenBrace {
                    self.pos += 1;
                    let b = self.block()?;
                    return Ok(self.mk_expr(ExprKind::Async(crate::ast::ASYNC_MOVE, b), lo));
                }
                self.closure(true, false, r, lo)
            }
            T::Ident if self.is_word(0, b"_") => {
                self.pos += 1;
                Ok(self.mk_expr(ExprKind::Underscore, lo))
            }
            T::Ident | T::RawIdent | T::PathSep | T::Lt | T::Shl | T::KwSelfValue | T::KwSelfType | T::KwSuper | T::KwCrate => {
                let path = self.path(true)?;
                if self.kind() == T::Not && matches!(self.nth(1), T::OpenParen | T::OpenBracket | T::OpenBrace) {
                    // rustc_parse expr.rs parse_expr_path_start: MacroInvocationWithQualifiedPath
                    if !path.no_qself() {
                        return Err(PErr { pos: lo, msg: "macros cannot use qualified paths".to_string() });
                    }
                    self.pos += 1;
                    let (delim, toks) = self.delim_tt()?;
                    self.macro_scope_miss.set(u32::MAX);
                    if let Some(def) = self.rules_macro(&path) {
                        // rustc_expand InvocationCollector: the expression's outer attributes are
                        // gated (visit_expr), except where the call is a list element by itself
                        // (filter_map_expr: an array's, a tuple's, a call's) or a method call's
                        // receiver (visit_method_receiver_expr)
                        let elem = self.list_elem_at.0 == lo && match self.kind() {
                            T::Comma => true,
                            T::CloseParen | T::CloseBracket | T::CloseBrace => self.list_elem_at.1 != ELEM_PAREN_FIRST,
                            T::Semi => self.list_elem_at.1 == ELEM_MAC_ARG,
                            _ => false,
                        };
                        let receiver = self.kind() == T::Dot && matches!(self.nth(1), T::Ident | T::RawIdent) && matches!(self.nth(2), T::OpenParen | T::PathSep);
                        self.include_as_expr = true;
                        self.cfg_select_rest.borrow_mut().clear();
                        let start = self.expand_call(&def, toks, lo);
                        self.include_as_expr = false;
                        let start = start?;
                        let rest = std::mem::take(&mut *self.cfg_select_rest.borrow_mut());
                        let include = def.builtin < crate::builtins::HOSTED && crate::builtins::from_id(def.builtin) == crate::builtins::Builtin::Include;
                        let e = self.in_expansion(start, |p| {
                            p.expn_attrs_ungated = elem || receiver;
                            let e = p.expr()?;
                            if p.kind() == T::Semi && def.builtin == 0 && crate::macros::uses::recording() {
                                let file = p.bctx.as_ref().map_or("", |c| c.path.as_str()).to_string();
                                crate::macros::uses::trailing_semi(&file, p.lo(), lo, &def.def_file);
                            }
                            if include { p.incomplete_include_check(); p.skip_to_eof(); }
                            p.eat(T::Semi);
                            Ok(e)
                        })?;
                        self.parse_cfg_select_rest(rest, 0)?;
                        return Ok(e);
                    }
                    if let Some(e) = self.builtin_mac_expr(&path, toks, lo)? {
                        return Ok(e);
                    }
                    // a macro the crate imports elsewhere, which no import of this module reaches
                    // (rules_macro_inner): rustc's resolve error, not a call left unexpanded
                    if let Some(seg) = self.ast.segs(path.segs).last().filter(|s| self.ast.seg_name(**s).lo == self.macro_scope_miss.get()) {
                        let name = String::from_utf8_lossy(self.seg_bytes(*seg)).trim_start_matches("r#").to_string();
                        return Err(PErr { pos: self.ast.seg_name(*seg).lo, msg: format!("cannot find macro `{name}` in this scope") });
                    }
                    let args = self.mac_args(&path, toks);
                    return Ok({ let m = self.ast.push_row(MacCall { path, delim, toks, args }); self.mk_expr(ExprKind::Mac(m), lo) });
                }
                if self.kind() == T::OpenBrace && r & NO_STRUCT == 0 {
                    return self.struct_expr(path, lo);
                }
                Ok(self.mk_expr(ExprKind::Path(path), lo))
            }
            _ => self.err("expected expression"),
        }
    }

    fn struct_expr(&mut self, path: Path, lo: u32) -> PResult<ExprId> {
        self.expect(T::OpenBrace)?;
        let mut fields = Vec::new();
        let mut base = None;
        let mut rest = false;
        while self.kind() != T::CloseBrace {
            let pend0 = self.pending_shape.len();
            let attrs = self.outer_attrs()?;
            let active = self.cfg_active(&attrs);
            if active && self.cfg_out == 0 { self.non_macro_attrs(&attrs)?; }
            let attrs = self.ast.push_list(attrs);
            if self.eat(T::DotDot) {
                if self.kind() != T::CloseBrace {
                    base = Some(self.expr()?);
                } else {
                    rest = true;
                }
                break;
            }
            let t = self.tok();
            if !matches!(t.kind, T::Ident | T::RawIdent | T::Int) {
                return self.err("expected field name");
            }
            self.pos += 1;
            let name = Ident { lo: t.lo, hi: t.hi };
            if self.eat(T::Colon) {
                let e = self.with_cfg_active(active, pend0, |p| p.expr())?;
                fields.push(FieldExpr::new(attrs, name, e, false));
            } else {
                if !active { self.pending_shape.truncate(pend0); }
                let seg = self.ast.mk_path_seg(SegKind::Ident, name, GenericArgsId::NONE);
                let segs = self.mk_segs([seg], false);
                let p = Path { segs, lo: t.lo };
                let e = self.mk_expr(ExprKind::Path(p), t.lo);
                fields.push(FieldExpr::new(attrs, name, e, true));
            }
            if !self.eat(T::Comma) {
                break;
            }
        }
        self.expect(T::CloseBrace)?;
        let fields = self.ast.push_list(fields);
        let row = self.ast.push_row(StructRow::new(path, fields, OptExprId::from(base), rest));
        Ok(self.mk_expr(ExprKind::Struct(row), lo))
    }

    fn closure(&mut self, is_async: bool, is_static: bool, r: u8, lo: u32) -> PResult<ExprId> {
        let inherit_overflow_checks = std::mem::take(&mut self.closure_inherit);
        let is_move = self.eat(T::KwMove);
        let mut params = Vec::new();
        if !self.eat(T::OrOr) {
            if !self.eat_or() {
                return self.err("expected closure");
            }
            while self.kind() != T::Or {
                let attrs = self.outer_attrs()?;
                let attrs = self.ast.push_list(attrs);
                let pat = self.pat_no_or()?;
                let ty = if self.eat(T::Colon) { Some(self.ty()?) } else { None };
                params.push(ClosureParam { attrs, pat, ty: OptTyId::from(ty) });
                if !self.eat(T::Comma) {
                    break;
                }
            }
            if !self.eat_or() {
                return self.err("expected `|`");
            }
        }
        let (ret, body) = if self.eat(T::RArrow) {
            let ty = self.ty()?;
            let blo = self.lo();
            self.no_block_frag()?;
            let b = self.block()?;
            (Some(ty), self.mk_expr(ExprKind::Block(b, OptIdent::NONE), blo))
        } else {
            (None, self.expr_bp(0, r)?)
        };
        if is_async {
            // `async |args| -> T { body }`: a closure returning its body as a coroutine that
            // owns the arguments and uses the closure's upvars (rustc async closures); the
            // declared return type is the coroutine's output (`{ let async: T = body; async }`,
            // the `async` token's text naming the binding: no user name can clash)
            let name = Ident { lo, hi: lo + 5 };
            let blo = self.ast.expr(body).lo;
            let stmts = match ret {
                Some(t) => {
                    let pat = self.mk_pat(Pat::Ident { by_ref: false, mutbl: false, name, sub: OptPatId::NONE });
                    let seg = self.ast.mk_path_seg(SegKind::Ident, name, GenericArgsId::NONE);
                    let segs = self.mk_segs([seg], false);
                    let path = Path { segs, lo: blo };
                    let tail = self.mk_expr(ExprKind::Path(path), blo);
                    let r = self.ast.push_row(LetStmt::new(List::EMPTY, pat, OptTyId::from(Some(t)), OptExprId::from(Some(body)), OptBlockId::NONE, false));
                    vec![Stmt::Let(r), Stmt::Expr(false, tail)]
                }
                None => vec![Stmt::Expr(false, body)],
            };
            let stmts = self.ast.push_list(stmts);
            let b = self.ast.push_block(List::EMPTY, stmts, blo, self.prev_hi());
            let fut = self.mk_expr(ExprKind::Async(crate::ast::ASYNC_CLOSURE_BODY, b), blo);
            let params = self.ast.push_list(params);
            let row = self.ast.push_row(ClosureRow { is_move, is_async, is_static, params, ret: OptTyId::NONE, body: fut, inherit_overflow_checks });
            return Ok(self.mk_expr(ExprKind::Closure(row), lo));
        }
        let params = self.ast.push_list(params);
        let row = self.ast.push_row(ClosureRow { is_move, is_async, is_static, params, ret: OptTyId::from(ret), body, inherit_overflow_checks });
        Ok(self.mk_expr(ExprKind::Closure(row), lo))
    }

    fn if_expr(&mut self, lo: u32) -> PResult<ExprId> {
        self.expect(T::KwIf)?;
        let cond = self.expr_cond()?;
        self.cond_check(cond, true)?;
        if self.kind() == T::OpenBrace {
            if let Some(pos) = self.inner_doc_before_pos() { return Err(PErr { pos, msg: "E0753: expected outer doc comment".into() }); }
        }
        let then = self.block()?;
        // a doc comment before `else` is an attribute of whatever follows: the `if` ends there
        let els = if !(self.kind() == T::KwElse && self.doc_before()) && self.eat(T::KwElse) {
            let elo = self.lo();
            if self.kind() == T::KwIf {
                Some(self.if_expr(elo)?)
            } else {
                let b = self.block()?;
                Some(self.mk_expr(ExprKind::Block(b, OptIdent::NONE), elo))
            }
        } else {
            None
        };
        Ok(self.mk_expr(ExprKind::If(cond, then, OptExprId::from(els)), lo))
    }

    /// rustc parse_expr_loop: a loop takes no `else`.
    fn no_loop_else(&mut self, what: &str) -> PResult<()> {
        if self.kind() == T::KwElse {
            return self.err(&format!("`{}...else` loops are not supported", what));
        }
        Ok(())
    }

    fn loop_expr(&mut self, label: Option<Ident>, lo: u32) -> PResult<ExprId> {
        self.expect(T::KwLoop)?;
        let b = self.block()?;
        self.no_loop_else("loop")?;
        Ok(self.mk_expr(ExprKind::Loop(b, OptIdent::from(label)), lo))
    }
    fn while_expr(&mut self, label: Option<Ident>, lo: u32) -> PResult<ExprId> {
        self.expect(T::KwWhile)?;
        let c = self.expr_cond()?;
        self.cond_check(c, true)?;
        let b = self.block()?;
        self.no_loop_else("while")?;
        let row = self.ast.push_row(WhileRow { cond: c, body: b, label: OptIdent::from(label) });
        Ok(self.mk_expr(ExprKind::While(row), lo))
    }
    fn for_expr(&mut self, label: Option<Ident>, lo: u32) -> PResult<ExprId> {
        self.expect(T::KwFor)?;
        let p = self.pat_top()?;
        self.expect(T::KwIn)?;
        let it = self.expr_ns()?;
        let b = self.block()?;
        self.no_loop_else("for")?;
        let row = self.ast.push_row(ForRow { pat: p, iter: it, body: b, label: OptIdent::from(label) });
        Ok(self.mk_expr(ExprKind::For(row), lo))
    }
}

#[inline]
fn is_str(k: T) -> bool {
    matches!(k, T::Str | T::RawStr)
}

/// A tuple field index: only the canonical decimal spelling names a field (`.00`, `.001`, `.0_1`
/// name none, rustc_hir_typeck check_expr_field compares the symbol with `sym::integer(index)`);
/// any other spelling is `u32::MAX`, which no tuple or struct has.
fn parse_index(s: &[u8]) -> u32 {
    match std::str::from_utf8(s).ok().and_then(crate::ast::tuple_index) {
        Some(n) => n,
        None => u32::MAX,
    }
}

/// Lex + parse one file.
pub fn parse_source<'a>(sess: &'a std::sync::Arc<crate::Session>, src: &'a [u8], edition: u16) -> Result<Parser<'a>, (u32, String)> {
    parse_source_mode(sess, src, edition, false)
}

pub fn parse_source_mode<'a>(sess: &'a std::sync::Arc<crate::Session>, src: &'a [u8], edition: u16, lazy: bool) -> Result<Parser<'a>, (u32, String)> {
    let mut toks = crate::lexer::LexToks::with_capacity(src.len() / 4);
    crate::lexer::lex_soa(src, edition, &mut toks).map_err(|e| (e.pos, e.msg.to_string()))?;
    let lowers = crate::lexer::validate_file_soa(src, &toks, edition).map_err(|e| (e.pos, e.msg.to_string()))?;
    let mut p = Parser::new(sess, src, toks, edition);
    p.lit_errs.extend(lowers.into_iter().map(|e| (e.pos, e.msg.into_owned())));
    p.lazy_bodies = lazy;
    p.parse_file().map_err(|e| (e.pos, e.msg))?;
    if let Some((pos, msg)) = p.lit_errs.first() {
        return Err((*pos, msg.clone()));
    }
    Ok(p)
}

/// The origin of a substituted fragment token at `pos` (tok_origin is ascending).
fn origin_of<'t>(tok_origin: impl Into<OSegRef<'t, Maps>>, pos: u32) -> Option<u32> {
    match tok_origin.into().floor_exact(pos) {
        Some((_, (t, o, n))) if pos < t + n => Some(o + (pos - t)),
        _ => None,
    }
}

/// The `use` items of a parser's tokens, scanned as they grow (`Parser::may_import`).
#[derive(Default)]
struct ImportSummary {
    scanned: usize,
    binds: crate::fxhash::HashSet<String>,
    globs: Vec<Vec<String>>,
    /// (module, name, kind): does a glob of `globs` name a proc macro `name` of that kind
    glob_hits: crate::fxhash::HashMap<(String, String, u8), bool>,
}

/// The edition of the token at `pos` (rustc `Span::edition`: the ExpnData edition of its
/// context's outer expansion, hygiene.rs): the file's for its own text and for fragments
/// substituted from it, a `macro_rules!` definition's for the tokens its body wrote, a proc
/// macro's crate's for the tokens it made (pm_editions), and the invoking text's for the rest of
/// built-in, derive and proc-macro output. `tables` gives the origin, rules, call-site and
/// made-token tables that hold `pos` (a lazily parsed body has its own).
fn edition_of<'a>(edition: u16, src_len: u32, mut pos: u32,
    tables: impl Fn(u32) -> (OSegRef<'a, Maps>, OSegRef<'a, Rules>, OSegRef<'a, Regions>, OSegRef<'a, Regions>)) -> u16 {
    for _ in 0..4096 {
        if pos < src_len { return edition; }
        let (origins, rules, calls, made) = tables(pos);
        if let Some((_, r)) = made.floor(pos) {
            if pos < r.1 { return r.2 as u16; }
        }
        if let Some(origin) = origin_of(origins, pos).filter(|&o| o != pos) { pos = origin; continue; }
        if let Some((_, r)) = rules.floor(pos) {
            if pos < r.1 { return r.3; }
        }
        match region_of(calls, pos).filter(|&call| call != pos) {
            Some(call) => pos = call,
            None => break,
        }
    }
    edition
}

/// `ParsedFile::diagnostic_pos` for positions asked mostly in rising order: the first lookup in
/// a position's expansion table walks forward from the last one (origin_table.rs FloorCursor).
pub struct DiagnosticPositions<'a> {
    file: &'a ParsedFile,
    /// the table walked (the file's, or a lazily parsed part's) and its cursor
    regions: Option<(&'a Table<Regions>, crate::origin_table::FloorCursor<'a, Regions>)>,
}

impl DiagnosticPositions<'_> {
    /// `diagnostic_pos(pos)`.
    pub fn at(&mut self, pos: u32) -> u32 {
        let file = self.file;
        if file.token_input || pos < file.src_len { return file.diagnostic_pos(pos); }
        let table = file.tables(pos).1;
        if self.regions.as_ref().is_none_or(|(t, _)| !std::ptr::eq(*t, table)) {
            self.regions = Some((table, OSegRef::from(table).floor_cursor()));
        }
        let (_, cursor) = self.regions.as_mut().expect("the cursor just set");
        match cursor.floor(pos) {
            // (the rest of the chain is call sites: no rising run)
            Some((_, r)) if pos <= r.1 && r.2 != pos => file.diagnostic_pos(r.2),
            _ => file.src_len,
        }
    }
}

/// The call site of the expansion whose text contains `pos` (regions ascending, disjoint).
fn region_of<'t>(exp_map: impl Into<OSegRef<'t, Regions>>, pos: u32) -> Option<u32> {
    let (_, r) = exp_map.into().floor(pos)?;
    if pos <= r.1 {
        Some(r.2)
    } else {
        None
    }
}

/// The expansion tables `authored_pos` reads at a position: fragment origins (tok_origin), call
/// sites (exp_map), macro_rules regions (rules_exp), body tokens' definition positions
/// (body_origin), and, while the file parses, fragments' `$x` positions (meta_origin).
struct AuthoredTables<'t> {
    tok_origin: OSegRef<'t, Maps>,
    exp_map: OSegRef<'t, Regions>,
    rules_exp: OSegRef<'t, Rules>,
    body_origin: OSegRef<'t, Maps>,
    meta_origin: Option<OSegRef<'t, Maps>>,
}

/// Where rustc reports a diagnostic about the token at `pos`: its emitter keeps the spans a
/// `macro_rules!` of this crate wrote and walks the others back to their call sites. In order:
/// the file's own text is itself; with `meta_origin` (a parse or match error), a fragment other
/// than a `tt` substituted for `$x` is at that `$x` (rustc transcribe_pnr: an invisible group
/// spanned there); a substituted fragment token is at its argument; a token a macro_rules of
/// this file wrote is at its place in the definition; anything else is at its expansion's call
/// site. Each step continues from where it lands (a fragment forwarded through two macros, a
/// macro defined by a macro).
fn authored_pos<'t>(mut pos: u32, src_len: u32, tables: impl Fn(u32) -> AuthoredTables<'t>) -> u32 {
    for _ in 0..4096 {
        if pos < src_len { return pos; }
        let t = tables(pos);
        if let Some((_, (at, var, n))) = t.meta_origin.and_then(|m| m.floor_exact(pos)) {
            if pos < at + n && var != pos {
                pos = var;
                continue;
            }
        }
        if let Some(o) = origin_of(t.tok_origin, pos) {
            pos = o;
            continue;
        }
        if let Some((_, r)) = t.rules_exp.floor(pos) {
            if pos < r.1 {
                if let Some(d) = origin_of(t.body_origin, pos) {
                    pos = d;
                    continue;
                }
            }
        }
        match region_of(t.exp_map, pos) {
            Some(c) if c != pos => pos = c,
            _ => break,
        }
    }
    pos.min(src_len)
}

/// Resolve macro positions before interpreting a source span. A full origin is terminal:
/// its offsets belong to authored bytes, never to another expansion's spelling buffer.
fn source_origin<'a>(mut pos: u32, exact: bool, src_len: u32,
    tables: impl Fn(u32) -> (OSegRef<'a, Maps>, OSegRef<'a, Regions>, OSegRef<'a, Origins>),
) -> Result<SourceSpan, u32> {
    for _ in 0..4096 {
        let (to, em, origins) = tables(pos);
        if exact {
            // AST ends (for example Block.hi) are exclusive. If no next token starts here,
            // that boundary still belongs to the preceding token's authored construct.
            let span = origins.floor(pos).map(|(_, o)| o).filter(|o| pos <= o.hi).map(|o| o.source);
            if let Some(span) = span { return Ok(span); }
        }
        if pos < src_len { break; }
        let next = if exact { origin_of(to, pos).or_else(|| region_of(em, pos)) } else { region_of(em, pos) };
        match next { Some(p) if p != pos => pos = p, _ => break }
    }
    Err(pos.min(src_len))
}

impl Parser<'_> {
    /// Where rustc reports a parse or match error at `pos` (authored_pos with the fragments'
    /// `$x` positions; the tables hold a lazily parsed part's rows over its file's).
    fn parse_error_pos(&self, pos: u32) -> u32 {
        authored_pos(pos, self.src.len() as u32, |_| AuthoredTables {
            tok_origin: self.tok_origin.view(), exp_map: self.exp_map.view(), rules_exp: self.rules_exp.view(),
            body_origin: self.body_origin.view(), meta_origin: Some(self.meta_origin.view()),
        })
    }

    pub fn source_span(&self, pos: u32) -> SourceSpan {
        match source_origin(pos, true, self.src.len() as u32, |_| (self.tok_origin.view(), self.exp_map.view(), self.token_origins.view())) {
            Ok(span) => span,
            Err(lo) => {
                let i = self.toks.partition_point(|t| t.lo <= lo);
                let hi = i.checked_sub(1).and_then(|i| self.toks.get(i)).filter(|t| lo < t.hi && t.hi <= self.src.len() as u32).map_or(lo, |t| t.hi);
                SourceSpan { file: 0, lo, hi }
            }
        }
    }

    /// The edition of the token at `pos` while parsing (ParsedFile::edition_at once published).
    pub fn edition_at(&self, pos: u32) -> u16 {
        edition_of(self.edition, self.src.len() as u32, pos, |_| (self.tok_origin.view(), self.rules_exp.view(), self.exp_map.view(), self.pm_editions.view()))
    }

    /// Source spans for nested proc-macro inputs. Ordinary Rust retains its parser offsets
    /// for hygiene; token-file inputs use explicit source IDs throughout the macro bridge.
    pub fn input_span(&self, lo: u32, hi: u32) -> Option<crate::pm_tokens::Span> {
        if !self.token_input && lo < self.src.len() as u32 { return None; }
        let mut span = self.source_span(lo).join(self.source_span(hi.saturating_sub(1).max(lo)));
        // Ordinary Rust keeps parser offsets for hygiene, except tokens authored in
        // an included file: those offsets belong to that file's immutable snapshot.
        if !self.token_input && span.file == 0 { return None; }
        let sources = self.sources.as_ref()?;
        if span.file == 0 { span.file = sources.source_id(&self.bctx.as_ref()?.path); }
        Some(sources.get(span.file).expect("validated token source").token_span(span))
    }

    fn append_origins(&mut self, expansion: &crate::builtins::Expansion, call: u32) {
        let base = (self.src.len() + self.ext.len()) as u32;
        // the tokens a proc macro made have its crate's edition, and are the macro's own code
        // (lints are not reported in them): a row for each run of them, also where the call
        // site gives the same edition
        for &(lo, hi, edition) in &expansion.editions {
            self.pm_editions.push((base + lo, base + hi, edition as u32));
        }
        if expansion.origins.is_empty() {
            let source = self.source_span(call);
            self.token_origins.extend(expansion.toks.iter().map(|t| TokenOrigin { lo: base + t.lo, hi: base + t.hi, source }));
            return;
        }
        let mut token = 0;
        for origin in &expansion.origins {
            while token < expansion.toks.len() && expansion.toks[token].hi <= origin.lo { token += 1; }
            let mut source = origin.source;
            if !self.token_input && source.file == 0 {
                // Preserve Rust's identifier and format-literal hygiene independently of the diagnostic arena.
                if source.hi > source.lo {
                    if let Some(t) = expansion.toks.get(token).filter(|t| matches!(t.kind, T::Ident | T::RawIdent | T::Str | T::RawStr) || (T::KwAs as u8..=T::KwTry as u8).contains(&(t.kind as u8))) {
                        let name_lo = t.lo + if t.kind == T::RawIdent { 2 } else { 0 };
                        self.tok_origin.push((base + name_lo, source.lo, t.hi - name_lo));
                    }
                }
                if source.lo >= self.src.len() as u32 {
                    source = self.source_span(source.lo).join(self.source_span(source.hi.saturating_sub(1).max(source.lo)));
                }
            }
            self.token_origins.push(TokenOrigin { source, ..origin.shifted(base) });
        }
    }
}

/// A local's hygiene context (rustc SyntaxContext for macro_rules): the marks applied, outermost
/// first; mark m is macro_rules expansion m of the file (empty: the root context).
pub type HygCtxt = Vec<u32>;

/// ParsedFile::expansion_kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExpnKind { Root, LocalRules, ExternalRules, Builtin }

/// Per-lazy-body flags, sorted by token index. A certified image keeps its word
/// pairs mapped. Reading a row never requires allocating or decoding the others.
#[derive(Debug)]
pub enum LazyFlags {
    Owned(Box<[(u32, u16)]>),
    Mapped(&'static [u32]),
}

impl LazyFlags {
    pub fn len(&self) -> usize {
        match self { Self::Owned(rows) => rows.len(), Self::Mapped(words) => words.len() / 2 }
    }
    pub fn is_empty(&self) -> bool { self.len() == 0 }

    pub fn get(&self, index: usize) -> Option<(u32, u16)> {
        match self {
            Self::Owned(rows) => rows.get(index).copied(),
            Self::Mapped(words) => {
                let row = words.get(index.checked_mul(2)?..)?.get(..2)?;
                Some((row[0], row[1].try_into().ok()?))
            }
        }
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = (u32, u16)> + '_ {
        // Keep individual lookups lazy. A whole-section consumer gets no rows if the
        // mapping cannot be decoded, including a partial final pair.
        let len = match self {
            Self::Owned(rows) => rows.len(),
            Self::Mapped(words) => {
                let (rows, tail) = words.as_chunks::<2>();
                if tail.is_empty() && rows.iter().all(|row| u16::try_from(row[1]).is_ok()) { rows.len() } else { 0 }
            }
        };
        (0..len).map(|i| match self {
            Self::Owned(rows) => rows[i],
            Self::Mapped(words) => (words[i * 2], words[i * 2 + 1] as u16),
        })
    }
}

impl PartialEq for LazyFlags {
    fn eq(&self, other: &Self) -> bool { self.iter().eq(other.iter()) }
}

type Registry = Option<std::sync::Arc<SourceRegistry>>;

/// Most files need no source registry. An image with snapshots opens its registry
/// once, when a diagnostic, macro expansion or body first asks for it.
pub enum FileSources {
    Ready(Registry),
    Deferred(Box<std::sync::LazyLock<Registry, Box<dyn FnOnce() -> Registry + Send + Sync>>>),
}

impl FileSources {
    pub fn deferred(open: impl FnOnce() -> Registry + Send + Sync + 'static) -> Self {
        Self::Deferred(Box::new(std::sync::LazyLock::new(Box::new(open))))
    }
}

impl std::ops::Deref for FileSources {
    type Target = Registry;
    fn deref(&self) -> &Registry {
        match self { Self::Ready(reg) => reg, Self::Deferred(reg) => reg }
    }
}

impl std::ops::DerefMut for FileSources {
    fn deref_mut(&mut self) -> &mut Registry {
        if let Self::Deferred(reg) = self { *self = Self::Ready((***reg).clone()); }
        match self { Self::Ready(reg) => reg, Self::Deferred(_) => unreachable!() }
    }
}

/// A parsed file that owns its source, tokens and tree.
pub struct ParsedFile {
    /// the file's source followed by the text of its macro expansions
    pub src: FileSrc,
    pub toks: crate::compact_toks::FileToks,
    /// Initial lexer token count and the surviving parser edits to that prefix.
    pub authored_n: u32,
    pub authored_patches: Box<[(u32, Tok)]>,
    pub ast: Ast,
    pub edition: u16,
    /// expansion text ranges -> call-site position
    pub exp_map: Table<Regions>,
    /// byte offset of each line start (built on the first position query)
    pub line_starts: std::sync::OnceLock<Vec<u32>>,
    /// length of the file's own source (expansion text follows it)
    pub src_len: u32,
    /// Cached path/source identity, shared by file metadata and front-image lookups.
    pub source_hash: std::sync::OnceLock<(String, u128)>,
    /// How this parse numbers the file (ParsedFile::numbering): on its first use, or its image's.
    pub numbering: std::sync::OnceLock<u128>,
    /// substituted fragment tokens -> their origin (Parser::tok_origin)
    pub tok_origin: Table<Maps>,
    pub token_origins: Table<Origins>,
    /// Whole-file TokenStream input: diagnostics use authored origins.
    pub token_input: bool,
    pub sources: FileSources,
    /// macro_rules expansion regions with their macro's definition position (Parser::rules_exp;
    /// u32::MAX: defined in another file) and the definition's edition
    pub rules_exp: Table<Rules>,
    /// macro_rules body tokens -> definition positions (Parser::body_origin)
    pub body_origin: Table<Maps>,
    /// substituted fragments -> their `$x` (Parser::meta_origin; a lazily parsed body's parse
    /// errors read it, and the part keeps none: its parse is the only reader)
    pub meta_origin: Table<Maps>,
    /// tokens a proc macro made, with its crate's edition (Parser::pm_editions)
    pub pm_editions: Table<Regions>,
    /// the fn bodies this parse skipped (FnSig::lazy_body) and what parsing them later needs
    pub lazy: FileLazy,
    /// Immutable body segments, published when their owners are demanded.
    pub part: FileParts,
    /// per item: (an impl's header, how many earlier impls of the file have that header)
    pub impl_heads: std::sync::OnceLock<Box<[(Box<[u8]>, u32)]>>,
    /// Where the arrays above are mapped from (None: they are on the heap).
    pub image: Option<ImageLoc>,
    /// Writes this file's lazily parsed part as an image (ImageSink::part) before it is published.
    pub sink: Option<std::sync::Arc<dyn ImageSink>>,
    /// The regions of the text whose lines count from another text (LineOrigins::locate).
    pub line_origins: LineOrigins,
    /// The authored tokens are a skeleton lex (`lexer::lex_skeleton_into`): fn bodies kept as
    /// `T::LazyBody` tokens, which parse_part lexes when it parses them.
    pub skeleton_lex: bool,
    /// Per `T::LazyBody` token: its index and its body's `skip_body::SB_*` flags, by index.
    pub lazy_flags: LazyFlags,
}

/// The regions of a file's text that were copied from another text and count their lines from
/// there. A save that holds items back for a restart (reload's hold_back) puts their running text
/// past the end of the saved text: line!(), column!() and the locations its code passes and panics
/// with name its line in the running file, as fns of it compiled before the save do. Per region,
/// in order: its start in this text (a line start), and the line and column the region's first
/// byte has in the text it came from. A region runs to the next one, or the end of the text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LineOrigins(pub Vec<(u32, u32, u32)>);

impl LineOrigins {
    /// Where the first region starts: the text before it is the file's own.
    pub fn start(&self) -> Option<u32> {
        self.0.first().map(|r| r.0)
    }

    /// The line and column of position `pos` (`here`: its line and column in this text), counted
    /// from where its region came from. `line_of` is a position's line in this text.
    pub fn locate(&self, pos: u32, here: (usize, usize), line_of: impl Fn(u32) -> usize) -> (usize, usize) {
        let i = self.0.partition_point(|r| r.0 <= pos);
        let Some(&(at, line, col)) = i.checked_sub(1).map(|i| &self.0[i]) else { return here };
        let first = line_of(at);
        if here.0 <= first { (line as usize, col as usize + here.1 - 1) } else { (line as usize + here.0 - first, here.1) }
    }
}

/// A written front image: the compiler's image store (its file name) and the entry's key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageLoc {
    pub store: std::sync::Arc<str>,
    pub key: u128,
}

/// Writes final front-end arrays as images and makes them slices of the mapping (the compiler's
/// image store, cache/front_run.rs): a file at its publication (Program, before it is shared), a
/// lazily parsed part before ParsedFile::part publishes it. Both are no-ops when the arrays do not
/// qualify or the write fails (they stay on the heap).
pub trait ImageSink: Send + Sync {
    /// Some(the image's bytes): `pf`'s arrays are mapped now (`pf.image` set)
    fn file(&self, path: &str, pf: &mut ParsedFile) -> Option<usize>;
    /// `part`/`ast`: the file's first lazily parsed part, not yet published; the bytes of the image
    /// written for it (0: none)
    fn part(&self, pf: &ParsedFile, part: &mut FilePart, ast: &mut Ast) -> usize;
}

/// A file's LazyCtx (None: the load skipped no body). A restored collected image keeps it
/// encoded until a body parse asks for it; whether there is one needs no decoding.
pub struct FileLazy {
    bytes: Option<&'static [u8]>,
    value: std::sync::OnceLock<Option<Box<LazyBodyCtx>>>,
}
impl Default for FileLazy {
    fn default() -> Self { None.into() }
}
impl From<Option<Box<LazyCtx>>> for FileLazy {
    fn from(v: Option<Box<LazyCtx>>) -> Self { Self::new(v.map(LazyBodyCtx::from_image)) }
}
impl FileLazy {
    fn new(value: Option<Box<LazyBodyCtx>>) -> Self {
        Self { bytes: None, value: std::sync::OnceLock::from(value) }
    }
    /// An encoded `Option<Box<LazyCtx>>` in a checksummed image.
    pub fn mapped(bytes: &'static [u8]) -> Self { Self { bytes: Some(bytes), value: std::sync::OnceLock::new() } }
    pub fn as_ref(&self) -> Option<&LazyBodyCtx> {
        self.value.get_or_init(|| {
            let mut r = crate::crate_image::Decode::new(self.bytes.expect("mapped LazyCtx"));
            crate::crate_image::read_lazy(&mut r).filter(|_| r.bytes.is_empty()).expect("checksummed collected LazyCtx")
                .map(LazyBodyCtx::from_image)
        }).as_deref()
    }
    pub fn is_some(&self) -> bool {
        match (self.value.get(), self.bytes) {
            (Some(v), _) => v.is_some(),
            // Both plain and compressed tags represent a present context.
            (None, Some(b)) => matches!(b.first(), Some(1 | 2)),
            (None, None) => false,
        }
    }
    pub fn is_none(&self) -> bool { !self.is_some() }
    pub fn take(&mut self) -> Self { std::mem::take(self) }
    /// The undecoded image bytes, if any (Codec copies them).
    pub fn image(&self) -> Option<&'static [u8]> { self.bytes.filter(|_| self.value.get().is_none()) }
}

/// Runtime context for a file's skipped bodies. Only the five fields of LazyCtx
/// belong in the v1 codec. A graph node owns its environment, never the image.
pub struct LazyBodyCtx {
    ctx: LazyCtx,
    pub env: Option<std::sync::Arc<crate::crates::CrateEnv>>,
}

impl LazyBodyCtx {
    fn from_image(ctx: Box<LazyCtx>) -> Box<Self> { Box::new(Self { ctx: *ctx, env: None }) }
}

impl std::ops::Deref for LazyBodyCtx {
    type Target = LazyCtx;
    fn deref(&self) -> &LazyCtx { &self.ctx }
}

/// The serializable part of the lazy context (crate_image::read_lazy).
pub struct LazyCtx {
    pub krate: String,
    pub path: String,
    pub module_path: String,
    /// inline `mod` stacks of bodies inside inline modules: (body's first token, names)
    pub mods: Vec<(u32, Vec<String>)>,
    /// the macro table's S2 formatting flag at the load (fmtmac: format family expansion)
    pub s2_fmt: bool,
}

/// File source bytes (`0..src_len` authored source followed by `src_len..` macro expansion text).
/// Cold parses start as `Plain(Arena::Owned(Vec<u8>))`. Mapped images store either raw
/// `Plain(Arena::Mapped)` (tiny/incompressible files) or `Deferred(Arc<DeferredSrc>)`
/// (LZ4-compressed or immutable-disk-backed, decoded lazily on first read).
#[derive(Clone)]
pub struct FileSrc(FileSrcStorage, std::sync::OnceLock<(u32, [u8; 32])>);

#[derive(Clone)]
enum FileSrcStorage {
    Plain(crate::arena::Arena<u8>),
    Deferred(std::sync::Arc<DeferredSrc>),
}

/// Backing representation for a deferred mapped `FileSrc`.
pub enum SrcBacking {
    /// Whole `authored ++ ext` LZ4 frame mapped in `front_run` (`S_SRC_LZ4`).
    Lz4(&'static [u8]),
    /// Authored `0..src_len` lives at an immutable disk path (`S_SRC_DISK`), verified against
    /// `hash`; expansion tail `src_len..` is raw mapped or LZ4-framed in `front_run`.
    Disk {
        path: Box<str>,
        hash: u128,
        ext_len: usize,
        ext_lz4: bool,
        ext_bytes: &'static [u8],
    },
}

struct DeferredSrc {
    src_len: usize,
    total_len: usize,
    backing: SrcBacking,
    materialized: std::sync::OnceLock<std::sync::Arc<Vec<u8>>>,
}

impl DeferredSrc {
    fn materialize(&self) -> &[u8] {
        self.materialized.get_or_init(|| match &self.backing {
            SrcBacking::Lz4(frame) => {
                let bytes = crate::lz4::decompress_framed(frame, self.total_len)
                    .expect("validated front source LZ4 frame");
                assert_eq!(bytes.len(), self.total_len);
                std::sync::Arc::new(bytes)
            }
            SrcBacking::Disk { path, hash, ext_len, ext_lz4, ext_bytes } => {
                let mut bytes = std::fs::read(path.as_ref())
                    .unwrap_or_else(|e| panic!("cached immutable source file vanished: {path}: {e}"));
                assert!(
                    bytes.len() == self.src_len && crate::crate_image::file_hash(path, &bytes) == *hash,
                    "cached immutable source file changed: {path}"
                );
                if *ext_len > 0 {
                    bytes.reserve_exact(*ext_len);
                    if *ext_lz4 {
                        let tail = crate::lz4::decompress_framed(ext_bytes, *ext_len)
                            .expect("validated front source disk expansion tail");
                        assert_eq!(tail.len(), *ext_len);
                        bytes.extend_from_slice(&tail);
                    } else {
                        bytes.extend_from_slice(ext_bytes);
                    }
                }
                assert_eq!(bytes.len(), self.total_len);
                std::sync::Arc::new(bytes)
            }
        })
    }
}

impl Default for FileSrc {
    fn default() -> Self { Self(FileSrcStorage::Plain(Default::default()), Default::default()) }
}

impl From<Vec<u8>> for FileSrc {
    fn from(v: Vec<u8>) -> Self { Self(FileSrcStorage::Plain(v.into()), Default::default()) }
}

impl From<crate::arena::Arena<u8>> for FileSrc {
    fn from(a: crate::arena::Arena<u8>) -> Self { Self(FileSrcStorage::Plain(a), Default::default()) }
}

impl std::ops::Deref for FileSrc {
    type Target = [u8];
    #[inline]
    fn deref(&self) -> &[u8] {
        match &self.0 {
            FileSrcStorage::Plain(a) => a,
            FileSrcStorage::Deferred(d) => d.materialize(),
        }
    }
}

impl FileSrc {
    pub fn mapped(bytes: &'static [u8]) -> Self {
        Self(FileSrcStorage::Plain(crate::arena::Arena::Mapped(bytes)), Default::default())
    }

    pub fn lz4(frame: &'static [u8], src_len: usize, total_len: usize, cold: Option<Vec<u8>>) -> Self {
        let materialized = match cold {
            Some(v) => std::sync::OnceLock::from(std::sync::Arc::new(v)),
            None => std::sync::OnceLock::new(),
        };
        Self(FileSrcStorage::Deferred(std::sync::Arc::new(DeferredSrc {
            src_len,
            total_len,
            backing: SrcBacking::Lz4(frame),
            materialized,
        })), Default::default())
    }

    pub fn disk(
        path: &str,
        hash: u128,
        src_len: usize,
        ext_len: usize,
        ext_lz4: bool,
        ext_bytes: &'static [u8],
        cold: Option<Vec<u8>>,
    ) -> Self {
        let materialized = match cold {
            Some(v) => std::sync::OnceLock::from(std::sync::Arc::new(v)),
            None => std::sync::OnceLock::new(),
        };
        Self(FileSrcStorage::Deferred(std::sync::Arc::new(DeferredSrc {
            src_len,
            total_len: src_len + ext_len,
            backing: SrcBacking::Disk {
                path: path.into(),
                hash,
                ext_len,
                ext_lz4,
                ext_bytes,
            },
            materialized,
        })), Default::default())
    }

    #[inline]
    pub fn len(&self) -> usize {
        match &self.0 {
            FileSrcStorage::Plain(a) => a.len(),
            FileSrcStorage::Deferred(d) => d.total_len,
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool { self.len() == 0 }

    #[inline]
    pub fn is_mapped(&self) -> bool {
        match &self.0 {
            FileSrcStorage::Plain(a) => a.is_mapped(),
            FileSrcStorage::Deferred(_) => true,
        }
    }

    #[inline]
    pub fn is_materialized(&self) -> bool {
        match &self.0 {
            FileSrcStorage::Plain(_) => true,
            FileSrcStorage::Deferred(d) => d.materialized.get().is_some(),
        }
    }

    pub fn heap_bytes(&self) -> usize {
        match &self.0 {
            FileSrcStorage::Plain(a) => a.heap_bytes(),
            FileSrcStorage::Deferred(d) => d.materialized.get().map_or(0, |a| a.capacity()),
        }
    }

    pub fn shrink_to_fit(&mut self) {
        if let FileSrcStorage::Plain(a) = &mut self.0 {
            a.shrink_to_fit();
        }
    }

    pub fn extend_from_slice(&mut self, x: &[u8]) {
        match &mut self.0 {
            FileSrcStorage::Plain(a) => a.extend_from_slice(x),
            FileSrcStorage::Deferred(d) => {
                let mut v = d.materialize().to_vec();
                v.extend_from_slice(x);
                self.0 = FileSrcStorage::Plain(v.into());
            }
        }
    }

    pub fn take_owned_vec(&mut self) -> Option<Vec<u8>> {
        match &mut self.0 {
            FileSrcStorage::Plain(crate::arena::Arena::Owned(v)) => {
                let _ = self.1.take();
                Some(std::mem::take(v))
            }
            _ => None,
        }
    }

    /// Pre-populates a deferred `FileSrc`'s shared `OnceLock` with an already-owned cold buffer,
    /// avoiding redundant decompression/reads during cold check while sharing the `Arc` with both
    /// `CompactTokProvider` and `SourceRegistry`.
    pub fn populate_cold(&mut self, cold: Vec<u8>) {
        if let FileSrcStorage::Deferred(d) = &self.0 {
            if d.materialized.set(std::sync::Arc::new(cold)).is_ok() { let _ = self.1.take(); }
        }
    }

    pub fn lz4_frame(&self) -> Option<&'static [u8]> {
        match &self.0 {
            FileSrcStorage::Deferred(d) => match &d.backing {
                SrcBacking::Lz4(f) => Some(*f),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn disk_backing(&self) -> Option<(&str, u128, usize, bool, &'static [u8])> {
        match &self.0 {
            FileSrcStorage::Deferred(d) => match &d.backing {
                SrcBacking::Disk { path, hash, ext_len, ext_lz4, ext_bytes } => {
                    Some((path, *hash, *ext_len, *ext_lz4, *ext_bytes))
                }
                _ => None,
            },
            _ => None,
        }
    }

    pub fn has_authored_sha256(&self, len: u32) -> bool {
        self.1.get().is_some_and(|(n, _)| *n == len)
    }

    /// One digest per immutable authored prefix. Replacing the source replaces
    /// the digest too. Appending expansion text leaves the prefix intact.
    /// The compiler can supply its hardware-accelerated SHA-256 implementation.
    pub fn authored_sha256(&self, len: u32, sha256: fn(&[u8]) -> [u8; 32]) -> [u8; 32] {
        let hash = || {
            assert!(len as usize <= self.len());
            self.with_authored(len as usize, sha256)
        };
        let &(n, digest) = self.1.get_or_init(|| (len, hash()));
        if n == len { digest } else { hash() }
    }

    /// Reads the authored prefix `0..src_len` without permanently materializing a deferred `FileSrc`.
    pub fn with_authored<R>(&self, src_len: usize, f: impl FnOnce(&[u8]) -> R) -> R {
        match &self.0 {
            FileSrcStorage::Plain(a) => f(&a[..src_len.min(a.len())]),
            FileSrcStorage::Deferred(d) => {
                if let Some(full) = d.materialized.get() {
                    return f(&full[..src_len.min(full.len())]);
                }
                match &d.backing {
                    SrcBacking::Lz4(frame) => {
                        let tmp = crate::lz4::decompress_framed_prefix(frame, src_len)
                            .expect("validated front source prefix");
                        f(&tmp)
                    }
                    SrcBacking::Disk { path, hash, .. } => {
                        let tmp = std::fs::read(path.as_ref())
                            .unwrap_or_else(|e| panic!("cached immutable source file vanished: {path}: {e}"));
                        assert!(
                            tmp.len() == src_len && crate::crate_image::file_hash(path, &tmp) == *hash,
                            "cached immutable source file changed: {path}"
                        );
                        f(&tmp)
                    }
                }
            }
        }
    }

    /// Authored prefix as `SourceBytes` when backed by a mapped slice or materialized shared buffer.
    pub fn to_source_bytes(&self, src_len: usize) -> Option<crate::source::SourceBytes> {
        match &self.0 {
            FileSrcStorage::Plain(crate::arena::Arena::Mapped(s)) => {
                Some(crate::source::SourceBytes::Mapped(&s[..src_len.min(s.len())]))
            }
            FileSrcStorage::Deferred(d) => d
                .materialized
                .get()
                .map(|a| crate::source::SourceBytes::SharedPrefix(a.clone(), src_len.min(a.len()))),
            FileSrcStorage::Plain(crate::arena::Arena::Owned(_)) => None,
        }
    }

    /// Consumes `self` and returns its `0..src_len` authored bytes as an owned `Vec<u8>`.
    pub fn into_authored_vec(self, src_len: usize) -> Vec<u8> {
        match self.0 {
            FileSrcStorage::Plain(crate::arena::Arena::Owned(mut v)) => {
                v.truncate(src_len);
                v
            }
            FileSrcStorage::Plain(crate::arena::Arena::Mapped(s)) => s[..src_len.min(s.len())].to_vec(),
            FileSrcStorage::Deferred(_) => self.with_authored(src_len, |b| b.to_vec()),
        }
    }
}

/// Expansion text of a body part. Most restored parts only need their offsets.
pub struct PartText(PartTextStorage);

enum PartTextStorage {
    Plain(crate::arena::Arena<u8>),
    Framed(Box<FramedText>),
}

struct FramedText {
    bytes: &'static [u8],
    len: usize,
    text: std::sync::OnceLock<crate::arena::Arena<u8>>,
}

impl From<Vec<u8>> for PartText {
    fn from(text: Vec<u8>) -> Self { Self(PartTextStorage::Plain(text.into())) }
}

impl PartText {
    pub fn mapped(text: &'static [u8]) -> Self {
        Self(PartTextStorage::Plain(crate::arena::Arena::Mapped(text)))
    }

    pub fn framed(bytes: &'static [u8], max_len: usize) -> Option<Self> {
        let len = crate::lz4::validated_len(bytes, max_len)?;
        Some(Self(PartTextStorage::Framed(Box::new(FramedText { bytes, len, text: Default::default() }))))
    }

    pub fn frame(&self) -> Option<&'static [u8]> {
        match &self.0 {
            PartTextStorage::Plain(_) => None,
            PartTextStorage::Framed(f) => Some(f.bytes),
        }
    }

    pub fn len(&self) -> usize {
        match &self.0 {
            PartTextStorage::Plain(text) => text.len(),
            PartTextStorage::Framed(f) => f.len,
        }
    }

    pub fn is_empty(&self) -> bool { self.len() == 0 }
}

impl std::ops::Deref for PartText {
    type Target = crate::arena::Arena<u8>;
    fn deref(&self) -> &Self::Target {
        match &self.0 {
            PartTextStorage::Plain(text) => text,
            PartTextStorage::Framed(f) => f.text.get_or_init(|| {
                crate::lz4::decompress_framed(f.bytes, f.len).expect("validated body expansion text").into()
            }),
        }
    }
}

/// A loader belongs to just this version of a file. It returns a complete,
/// unpublished pair or a miss. In particular it cannot append a partial AST.
type LoadPart = dyn Fn(&ParsedFile) -> Option<(FilePart, Ast)> + Send + Sync;

struct DeferredPart {
    load: Box<LoadPart>,
    owner: std::sync::atomic::AtomicU32,
    publishing: std::sync::atomic::AtomicBool,
}

/// The file cell is the commit point for both halves. Ast also needs its own
/// link for arena indexing. During the final link, a reader that can already
/// see that AST must acquire the file cell, even through a non-demanding get.
#[derive(Default)]
pub struct FileParts {
    ready: std::sync::OnceLock<Box<FilePart>>,
    deferred: Option<Box<DeferredPart>>,
}

impl FileParts {
    pub fn get(&self) -> Option<&Box<FilePart>> {
        self.ready.get().or_else(|| {
            self.deferred.as_ref()?.publishing.load(std::sync::atomic::Ordering::Acquire).then(|| self.ready.wait())
        })
    }

    pub fn get_mut(&mut self) -> Option<&mut Box<FilePart>> { self.ready.get_mut() }

    pub fn take(&mut self) -> Option<Box<FilePart>> {
        self.deferred = None;
        self.ready.take()
    }

    pub fn set(&mut self, part: Box<FilePart>) -> Result<(), Box<FilePart>> {
        self.deferred = None;
        self.ready.set(part)
    }
}

/// A file's lazily parsed fn bodies: their nodes continue the file's arena ids (in
/// `ast.part`), their macro expansions its positions (from `src.len()`) and token indices
/// (from `toks.len()`). The default policy batches ordinary bodies in item order;
/// Rust demand mode and generated bodies append one segment per requested body.
/// Each version owns its IDs; reload matches closures by ordinal within their owner.
pub struct FilePart {
    pub src_base: u32,
    pub tok_base: u32,
    pub rules_base: u32,
    pub rules_exp: Table<Rules>,
    pub body_origin: Table<Maps>,
    pub pm_editions: Table<Regions>,
    pub next: std::sync::OnceLock<Box<FilePart>>,
    pub ext: PartText,
    pub toks: crate::packed::PackedToks,
    pub exp_map: Table<Regions>,
    pub tok_origin: Table<Maps>,
    pub token_origins: Table<Origins>,
    /// per skipped fn item, in item order: its body block and the body's arena ranges
    /// [expr lo, expr hi, pat lo, pat hi), or the body's parse error
    pub bodies: PartBodies,
    /// Where the part's arrays (and its AST part's) are mapped from (None: on the heap).
    pub image: Option<ImageLoc>,
}

/// FilePart::bodies: a parse's list, or a restored part image's rows
/// [item, block, expr lo, expr hi, pat lo, pat hi] (an image records only parsed bodies).
pub enum PartBodies {
    Parsed(Vec<(u32, BodyResult)>),
    Mapped(&'static [u32]),
}
impl PartBodies {
    pub fn len(&self) -> usize { match self { Self::Parsed(v) => v.len(), Self::Mapped(rows) => rows.len() / 6 } }
    pub fn is_empty(&self) -> bool { self.len() == 0 }
    pub fn get(&self, item: u32) -> Option<BodyResult> {
        match self {
            Self::Parsed(v) => Some(v[v.binary_search_by_key(&item, |b| b.0).ok()?].1.clone()),
            Self::Mapped(rows) => {
                // rows are in item order, like a parse's list
                let (mut lo, mut hi) = (0, rows.len() / 6);
                while lo < hi {
                    let mid = (lo + hi) / 2;
                    let c = &rows[mid * 6..mid * 6 + 6];
                    match c[0].cmp(&item) {
                        std::cmp::Ordering::Less => lo = mid + 1,
                        std::cmp::Ordering::Greater => hi = mid,
                        std::cmp::Ordering::Equal => return Some(Ok((BlockId(c[1]), [c[2], c[3], c[4], c[5]]))),
                    }
                }
                None
            }
        }
    }
    pub fn iter(&self) -> Box<dyn Iterator<Item = (u32, BodyResult)> + '_> {
        match self {
            Self::Parsed(v) => Box::new(v.iter().cloned()),
            Self::Mapped(rows) => Box::new(rows.chunks_exact(6).map(|c| (c[0], Ok((BlockId(c[1]), [c[2], c[3], c[4], c[5]]))))),
        }
    }
}
impl std::fmt::Debug for PartBodies {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.debug_list().entries(self.iter()).finish() }
}

pub type BodyResult = Result<(BlockId, [u32; 4]), String>;

impl ParsedFile {
    pub fn lazy_flags(&self) -> &LazyFlags { &self.lazy_flags }
    pub fn token_origins(&self) -> &Table<Origins> { &self.token_origins }
    pub fn sources(&self) -> Option<&std::sync::Arc<SourceRegistry>> { self.sources.as_ref() }

    /// Whether the fn item at `item_lo` with its body at `body_lo` returns an `impl Trait`.
    pub fn returns_impl(&self, item_lo: u32, body_lo: u32) -> bool {
        // `impl Trait` in the return type: callers' types are the body's. (In an argument the
        // fn is generic: an instance is a slot of its own, keyed by this body.) An `impl` after
        // the first `->` outside brackets: an arrow inside the generics (`F: Fn() -> u32`)
        // comes first and only makes an argument's `impl` count as the return's.
        if body_lo <= item_lo {
            return false;
        }
        #[inline]
        fn scan(iter: impl Iterator<Item = Tok>) -> bool {
            let mut depth = 0i32;
            let mut ret = false;
            for t in iter {
                match t.kind {
                    T::OpenParen | T::OpenBracket | T::OpenBrace => depth += 1,
                    T::CloseParen | T::CloseBracket | T::CloseBrace => depth -= 1,
                    T::RArrow if depth <= 0 => ret = true,
                    _ => {}
                }
                if ret && t.kind == T::KwImpl {
                    return true;
                }
            }
            false
        }
        // Fast path for sparse tokens: check the fn header bytes `item_lo..body_lo` (~40 B)
        // directly when they lie in one contiguous segment, skipping ~99.5% of functions with
        // no `->` or `impl` in ~3 ns and avoiding both allocation and full-file materialization.
        if self.toks.is_sparse() && !self.token_input {
            let same_seg = body_lo <= self.src_len
                || (item_lo >= self.src_len && (body_lo as usize) <= self.src.len());
            if same_seg {
                let slice = self.bytes(item_lo, body_lo);
                if let Ok(s) = std::str::from_utf8(slice) {
                    if !s.contains("->") || !s.contains("impl") {
                        return false;
                    }
                }
                let mut toks = Vec::new();
                if crate::lexer::lex(slice, self.edition, &mut toks).is_ok() {
                    return scan(toks.into_iter());
                }
            }
        }
        let t0 = self.toks.partition_point(|t| t.lo < item_lo);
        scan(self.toks.iter_from(t0).take_while(move |t| t.lo < body_lo))
    }

    /// One file-aware diagnostic lookup. Rust retains macro invocation blame; token-file
    /// input follows copied fragments and full spans, regardless of the file extension.
    pub fn source_span(&self, pos: u32) -> SourceSpan {
        if self.token_input {
            let resolved = source_origin(pos, true, self.src_len, |pos| {
                let (to, em) = self.tables(pos);
                let origins = if pos as usize >= self.src.len() {
                    self.part_at(pos).map_or(&self.token_origins, |p| &p.token_origins)
                } else { &self.token_origins };
                (to.into(), em.into(), origins.into())
            });
            if let Ok(span) = resolved { return span; }
        }
        let (lo, hi) = self.legacy_diagnostic_span(pos);
        SourceSpan { file: 0, lo, hi }
    }

    /// The path of the file whose text the tokens at `pos` were authored in, when that is not
    /// this file's own (an `include!`d file's items), else None.
    pub fn authored_path(&self, pos: u32) -> Option<String> {
        let sources = self.sources.as_ref()?;
        let span = source_origin(pos, true, self.src_len, |pos| {
            let (to, em) = self.tables(pos);
            let origins = if pos as usize >= self.src.len() {
                self.part_at(pos).map_or(&self.token_origins, |p| &p.token_origins)
            } else { &self.token_origins };
            (to.into(), em.into(), origins.into())
        }).ok()?;
        if span.file == 0 { return None; }
        sources.get(span.file).ok().map(|s| s.path.clone())
    }

    /// Warm images use private source IDs until publication into their Program's registry.
    pub fn bind_sources(&mut self, path: &str, sources: &std::sync::Arc<SourceRegistry>) -> Result<(), String> {
        let Some(old) = &*self.sources else { return Ok(()); };
        if std::sync::Arc::ptr_eq(old, sources) { return Ok(()); }
        let mut ids = crate::fxhash::HashMap::default();
        for origin in self.token_origins.iter().chain(self.parts().flat_map(|p| p.token_origins.iter())) {
            let id = origin.source.file;
            if id == 0 || ids.contains_key(&id) { continue; }
            let src = old.get(id)?;
            ids.insert(id, match &src.src {
                crate::source::SourceBytes::Shared(bytes) => sources.register(&src.path, bytes.clone())?,
                crate::source::SourceBytes::SharedPrefix(_, _) => sources.register_bytes(&src.path, src.src.clone())?,
                crate::source::SourceBytes::Mapped(bytes) => sources.register_mapped(&src.path, bytes)?,
            });
        }
        self.token_origins = self.token_origins.remap_files(|f| ids[&f]);
        let mut part = self.part.get_mut();
        while let Some(p) = part {
            p.token_origins = p.token_origins.remap_files(|f| ids[&f]);
            part = p.next.get_mut();
        }
        // Include the current source for nested macros in bodies parsed after restoration.
        if self.token_input {
            let authored = self.src.with_authored(self.src_len as usize, |b| std::sync::Arc::<[u8]>::from(b));
            sources.register(path, authored)?;
        }
        *self.sources = Some(sources.clone());
        Ok(())
    }

    /// Reuse the hash of this exact path and authored text from the
    /// prescan or collected file metadata. A hash taken already stays.
    pub fn seed_source_hash(&self, path: String, hash: u128) {
        let _ = self.source_hash.set((path, hash));
    }

    /// Gives `numbering()` its value ahead: `numbering` is that hash as an earlier process took
    /// it of this very parse (a collected restore's file metadata, written from `numbering()`).
    /// A numbering computed already stays.
    pub fn seed_numbering(&self, numbering: u128) {
        let _ = self.numbering.set(numbering);
    }

    pub fn source_hash(&self, path: &str) -> u128 {
        let (cached_path, hash) = self.source_hash.get_or_init(|| {
            (path.to_string(), self.src.with_authored(self.src_len as usize, |b| crate::crate_image::file_hash(path, b)))
        });
        if cached_path == path {
            *hash
        } else {
            self.src.with_authored(self.src_len as usize, |b| crate::crate_image::file_hash(path, b))
        }
    }

    /// How this parse numbered the file's expressions, patterns, blocks and the rest (the ids a
    /// closure slot, a site or a type names): the arena ends of its tree, the fn bodies it
    /// skipped, and what parsing those (ParsedFile::part) takes besides the file and its crate:
    /// the part numbers them after the tree's ends, in source order. The same text is not
    /// always parsed the same way: which macro calls a load expands into the tree and which
    /// bodies it skips depend on the load (a demand load's outline, the macro names in scope),
    /// so two programs can number one text differently. An id is only meaningful with the
    /// numbering it was made in.
    pub fn numbering(&self) -> u128 {
        *self.numbering.get_or_init(|| {
            let mut h = crate::sip::Sip128::new();
            h.str("parse-numbering");
            for end in self.ast.ends() { h.u32(end); }
            for it in self.ast.items.iter() {
                if let ItemKind::Fn(sig, body, _) = it.kind {
                    if body.is_none() {
                        if let Some(r) = self.ast.fn_sig(sig).lazy_body.get() { h.u32(r.lo); h.u32(r.hi); }
                    }
                }
            }
            match self.lazy.as_ref() {
                Some(ctx) => { h.u8(1); h.u8(ctx.s2_fmt as u8); }
                None => h.u8(0),
            }
            h.finish128()
        })
    }

    /// An impl item's header text (up to its first item, whitespace dropped) and its ordinal
    /// among the file's earlier impls with the same header (twins: two `impl Foo` blocks, a
    /// macro's impls). A position-free identity for the impl (stable::def_ident). None: not
    /// an impl of this file.
    pub fn impl_head(&self, item: ItemId) -> Option<(&[u8], u32)> {
        let v = self.impl_heads.get_or_init(|| {
            let mut seen: std::collections::HashMap<Vec<u8>, u32> = std::collections::HashMap::new();
            self.ast.items.iter().map(|it| {
                let ItemKind::Impl(row) = &it.kind else { return (Box::default(), 0) };
                let end = self.ast.list(self.ast.row(*row).items).first().map_or(it.hi, |&c| self.ast.item(c).lo.min(it.hi));
                let head: Vec<u8> = self.bytes(it.lo, end.max(it.lo)).iter().copied().filter(|c| !c.is_ascii_whitespace()).collect();
                let n = seen.entry(head.clone()).or_insert(0);
                *n += 1;
                (head.into_boxed_slice(), *n - 1)
            }).collect()
        });
        let (h, n) = v.get(item.0 as usize)?;
        (!h.is_empty()).then_some((&h[..], *n))
    }

    /// The position in the file's own text a position comes from: macro expansion positions
    /// followed back to their call sites (a position in the text is its own).
    pub fn call_site(&self, mut pos: u32) -> u32 {
        for _ in 0..4096 {
            match region_of(self.tables(pos).1, pos) {
                Some(p) if p != pos => pos = p,
                _ => break,
            }
        }
        pos
    }

    /// The expansion text that holds `pos`: its start and its call site (None: the file's own text).
    pub fn expansion_at(&self, pos: u32) -> Option<(u32, u32)> {
        let (_, r) = OSegRef::from(self.tables(pos).1).floor(pos)?;
        (pos <= r.1).then_some((r.0, r.2))
    }

    /// Whether a position is in `lo..hi` or comes from a macro call written there.
    pub fn expands_within(&self, mut pos: u32, lo: u32, hi: u32) -> bool {
        for _ in 0..4096 {
            if pos >= lo && pos < hi { return true; }
            match region_of(self.tables(pos).1, pos) {
                Some(p) if p != pos => pos = p,
                _ => return false,
            }
        }
        false
    }

    /// Attach only to an unpublished, independently restorable first segment.
    /// Edits create a new ParsedFile. Taking the old segment retires its loader.
    pub fn defer_part(&mut self, load: impl Fn(&ParsedFile) -> Option<(FilePart, Ast)> + Send + Sync + 'static) -> bool {
        if self.lazy.is_none() || self.part.deferred.is_some() || self.part.get().is_some() || self.ast.part.get().is_some() {
            return false;
        }
        self.part.deferred = Some(Box::new(DeferredPart {
            load: Box::new(load), owner: Default::default(), publishing: Default::default(),
        }));
        true
    }

    /// Parse a file's skipped ordinary bodies together, on the first need of any of them, in
    /// source order: their expression/pattern IDs are a function of the file alone, so IDs that
    /// outlive a run (closure slot keys in the code cache) mean the same expression in the next
    /// one. (Per-item parsing in demand order numbered them differently in every run.)
    /// A file with an image gets its part written and mapped (ImageSink::part) before the part
    /// and its AST are published: readers never hold heap part arrays that later go away.
    pub fn part(&self, cfg: &crate::cfg::CfgSet) -> Option<&FilePart> {
        use std::sync::atomic::Ordering;
        if self.lazy.is_none() { return None; }
        if let Some(part) = self.part.get() { return Some(part); }
        let deferred = self.part.deferred.as_deref();
        // A recursive lookup has no body yet. Only other threads may wait
        // for the initializer. Clear the owner on unwind so a retry can win.
        if deferred.is_some_and(|d| d.owner.load(Ordering::Relaxed) == crate::conc::thread_id()) { return None; }
        Some(self.part.ready.get_or_init(|| {
            struct Loading<'a>(&'a DeferredPart);
            impl Drop for Loading<'_> {
                fn drop(&mut self) { self.0.owner.store(0, Ordering::Relaxed); }
            }
            let _loading = deferred.map(|d| {
                d.owner.store(crate::conc::thread_id(), Ordering::Relaxed);
                Loading(d)
            });
            let (fp, ast) = deferred.and_then(|d| (d.load)(self)).unwrap_or_else(|| {
                let (mut fp, mut ast) = parse_part(self, cfg);
                if let (Some(sink), Some(_)) = (&self.sink, &self.image) {
                    sink.part(self, &mut fp, &mut ast);
                }
                (fp, ast)
            });
            let mut tail = &self.ast;
            while let Some(next) = tail.part.get() { tail = next; }
            let (fp, ast) = (Box::new(fp), Box::new(ast));
            // No callbacks, allocation or fallible work after this point.
            if let Some(d) = deferred { d.publishing.store(true, Ordering::Release); }
            assert!(tail.part.set(ast).is_ok());
            fp
        }))
    }

    /// The body a fn item's load skipped (`cfg`: the file's crate's): its block and its arena
    /// ranges [expr lo, expr hi, pat lo, pat hi). Rust demand mode parses just this item.
    /// None: the item has no skipped body.
    pub fn lazy_body(&self, item: ItemId, cfg: &crate::cfg::CfgSet) -> Option<Result<(BlockId, [u32; 4]), String>> {
        match &self.ast.item(item).kind {
            ItemKind::Fn(sig, body, _) if body.is_none() && self.ast.fn_sig(*sig).lazy_body.is_some() => {}
            _ => return None,
        }

        let part = self.part(cfg)?;
        part.bodies.get(item.0)
    }

    /// The text at positions [lo, hi): the file's source and expansions, then its lazily parsed
    /// bodies' expansions.
    pub fn bytes(&self, lo: u32, hi: u32) -> &[u8] {
        let n = self.src.len() as u32;
        if lo >= n {
            if let Some(p) = self.part_at(lo) {
                let (a, b) = ((lo - p.src_base) as usize, (hi - p.src_base) as usize);
                return &p.ext[a.min(p.ext.len())..b.min(p.ext.len())];
            }
        }
        &self.src[(lo as usize).min(self.src.len())..(hi as usize).min(self.src.len())]
    }

    /// Token `i`: the file's, then its lazily parsed bodies' expansion tokens.
    pub fn tok(&self, i: u32) -> Tok {
        match self.toks.get(i as usize) {
            Some(t) => t,
            None => self.parts().find_map(|p| p.toks.get(i.wrapping_sub(p.tok_base) as usize)).unwrap_or(Tok { kind: T::Eof, lo: 0, hi: 0 }),
        }
    }

    /// The source view cfg evaluation reads (cfg::Src), lazily parsed bodies included.
    pub fn src_view(&self) -> crate::cfg::Src<'_> {
        crate::cfg::Src { src: &self.src, plain: &[], ext: &[], parts: Some(self) }
    }

    /// The expansion tables that hold position `pos` (the lazily parsed bodies' own past the
    /// file's text).
    #[inline]
    fn tables(&self, pos: u32) -> (&Table<Maps>, &Table<Regions>) {
        if pos as usize >= self.src.len() {
            if let Some(p) = self.part_at(pos) {
                return (&p.tok_origin, &p.exp_map);
            }
        }
        (&self.tok_origin, &self.exp_map)
    }

    /// Drops the growth slack of every array (a parsed file is never appended to again; the
    /// arrays grew by doubling, ~30% of their capacity was unused).
    pub fn shrink(&mut self) {
        self.src.shrink_to_fit();
        self.ast.shrink();
    }

    /// The hygiene context of an identifier at `pos` (rustc: a token of a macro_rules body gets
    /// the expansion's mark, a substituted fragment keeps its own context, a built-in macro's
    /// output the context of its call). Marks of macros defined by expansions are not chained.
    pub fn hyg_ctxt(&self, pos: u32) -> HygCtxt {
        let mut out = Vec::new();
        self.hyg_ctxt_into(pos, &mut out, 0);
        out
    }

    fn hyg_ctxt_into(&self, mut pos: u32, out: &mut Vec<u32>, depth: u32) {
        if depth > 32 {
            return;
        }
        for _ in 0..4096 {
            if pos < self.src_len {
                return;
            }
            let (to, em) = self.tables(pos);
            if let Some(o) = origin_of(to, pos) {
                pos = o;
                continue;
            }
            let part = self.part_at(pos);
            let (rules, bodies, base) = part.map_or((&self.rules_exp, &self.body_origin, 0), |p| (&p.rules_exp, &p.body_origin, p.rules_base));
            if let Some((k, r)) = OSegRef::from(rules).floor(pos) {
                if pos < r.1 {
                    // the token's context in the definition (a macro made by a macro), then
                    // this expansion's mark
                    if let Some(d) = origin_of(bodies, pos) {
                        self.hyg_ctxt_into(d, out, depth + 1);
                    }
                    out.push(base + k as u32);
                    return;
                }
            }
            match region_of(em, pos) {
                Some(c) => pos = c,
                None => return,
            }
        }
    }

    /// Whether a binding (local or label) made at `bpos` is the one a use at `upos` with the
    /// same name sees (rustc hygiene for macro_rules: the binding's context must be the use's
    /// with marks removed only for macros defined, in this file, after the binding).
    pub fn hyg_visible(&self, bpos: u32, upos: u32) -> bool {
        let c = self.hyg_ctxt(upos);
        let bc = self.hyg_ctxt(bpos);
        c.len() >= bc.len()
            && c[..bc.len()] == bc[..]
            && c[bc.len()..].iter().all(|m| {
                let d = self.hyg_def_pos(*m);
                d != u32::MAX && self.pos_before(bpos, d)
            })
    }

    /// Where the token at `pos` was written (rustc: the outer expansion of its span's context):
    /// the file's own text or a fragment substituted from it, the body of a `macro_rules!`
    /// defined in this file, of one defined elsewhere (another crate's: lints are not reported
    /// in it), or the output of a built-in / derive / proc macro (compiler-generated).
    pub fn expansion_kind(&self, mut pos: u32) -> ExpnKind {
        for _ in 0..4096 {
            if pos < self.src_len {
                return ExpnKind::Root;
            }
            let (to, _) = self.tables(pos);
            if let Some(o) = origin_of(to, pos) {
                pos = o;
                continue;
            }
            let rules = self.part_at(pos).map_or(&self.rules_exp, |p| &p.rules_exp);
            if let Some((_, r)) = OSegRef::from(rules).floor(pos) {
                if pos < r.1 {
                    return if r.2 != u32::MAX { ExpnKind::LocalRules } else { ExpnKind::ExternalRules };
                }
            }
            return ExpnKind::Builtin;
        }
        ExpnKind::Root
    }

    /// The edition of the token at `pos` (edition_of).
    pub fn edition_at(&self, pos: u32) -> u16 {
        edition_of(self.edition, self.src_len, pos, |pos| {
            let (origins, calls) = self.tables(pos);
            let part = self.part_at(pos);
            let rules = part.map_or(&self.rules_exp, |p| &p.rules_exp);
            let made = part.map_or(&self.pm_editions, |p| &p.pm_editions);
            (origins.into(), rules.into(), calls.into(), made.into())
        })
    }

    /// An identity for the expansion whose text holds `pos`: 0 for the file's own text, the start
    /// of the `macro_rules!` output region for a rules expansion, 1 for derive / attribute /
    /// built-in output.
    pub fn expansion_region_id(&self, pos: u32) -> u32 {
        if pos < self.src_len { return 0; }
        let rules = self.part_at(pos).map_or(&self.rules_exp, |p| &p.rules_exp);
        if let Some((_, r)) = OSegRef::from(rules).floor(pos) {
            if pos < r.1 { return r.0.max(2); }
        }
        1
    }

    /// Whether the token at `pos` is one a proc macro made (spanned at its call: rustc's
    /// `Span::call_site()`, `mixed_site()` and `def_site()`), or comes from one through a
    /// substitution. rustc gives such a token the macro's expansion as its context, and
    /// `Span::in_external_macro` holds for every proc macro's expansion (a derive, an attribute
    /// or a function-like one): lints are not reported there. The token may still map to the
    /// call site for its hygiene (append_origins), which expansion_kind follows.
    pub fn made_by_proc_macro(&self, mut pos: u32) -> bool {
        for _ in 0..4096 {
            if pos < self.src_len {
                return false;
            }
            let made = self.part_at(pos).map_or(&self.pm_editions, |p| &p.pm_editions);
            if let Some((_, r)) = OSegRef::from(made).floor(pos) {
                if pos < r.1 {
                    return true;
                }
            }
            match origin_of(self.tables(pos).0, pos) {
                Some(o) => pos = o,
                None => return false,
            }
        }
        false
    }

    /// Which kind of expansion's text holds position `pos` (not following the origin of a token
    /// substituted from the call site): the file's own text, the output of a `macro_rules!`
    /// (this file's or another's), or the output of a derive / attribute / built-in macro.
    pub fn expansion_region_kind(&self, pos: u32) -> ExpnKind {
        if pos < self.src_len { return ExpnKind::Root; }
        let rules = self.part_at(pos).map_or(&self.rules_exp, |p| &p.rules_exp);
        if let Some((_, r)) = OSegRef::from(rules).floor(pos) {
            if pos < r.1 {
                return if r.2 != u32::MAX { ExpnKind::LocalRules } else { ExpnKind::ExternalRules };
            }
        }
        ExpnKind::Builtin
    }

    /// Where rustc reports a lint about the token at `pos`: a token written in the body of a
    /// `macro_rules!` defined in this file stays at its place in the definition, a substituted
    /// fragment is at the call's argument, anything else maps to the call site as in
    /// `diagnostic_pos`.
    pub fn lint_pos(&self, pos: u32) -> u32 {
        authored_pos(pos, self.src_len, |pos| {
            let (to, em) = self.tables(pos);
            let (rules, bodies) = self.part_at(pos).map_or((&self.rules_exp, &self.body_origin), |p| (&p.rules_exp, &p.body_origin));
            AuthoredTables { tok_origin: to.into(), exp_map: em.into(), rules_exp: rules.into(), body_origin: bodies.into(), meta_origin: None }
        })
    }

    /// The line and column where rustc reports a diagnostic at `pos` (lint_pos; a whole-file
    /// token input's own origins name its authored text): for the printers that make their own
    /// `path:L:C` line.
    pub fn error_line_col(&self, pos: u32) -> (usize, usize) {
        self.line_col(if self.token_input { pos } else { self.lint_pos(pos) })
    }

    /// The definition position of mark `m`'s macro (u32::MAX: another file).
    pub fn hyg_def_pos(&self, m: u32) -> u32 {
        self.rules_exp.get(m as usize).or_else(|| self.parts().find_map(|p| p.rules_exp.get(m.wrapping_sub(p.rules_base) as usize))).map_or(u32::MAX, |r| r.2)
    }

    /// Whether position `a` comes before `b` in the program text: positions in the same
    /// expansion compare directly, else the source positions they stand for.
    pub fn pos_before(&self, a: u32, b: u32) -> bool {
        // Forwarded fragments keep their written order in the enclosing expansion.
        // Comparing their forwarding invocations instead can collapse both positions
        // onto one outer call and hide a local from a nested macro's definition.
        let original = |mut pos: u32| {
            for _ in 0..4096 {
                if pos < self.src_len { break; }
                match origin_of(self.tables(pos).0, pos) {
                    Some(o) if o != pos => pos = o,
                    _ => break,
                }
            }
            pos
        };
        let (a, b) = (original(a), original(b));
        let reg = |p: u32| -> Option<(usize, bool)> {
            if p < self.src_len {
                return None;
            }
            let em = self.tables(p).1;
            OSegRef::from(em).floor(p).filter(|(_, r)| p <= r.1).map(|(k, _)| (k, p as usize >= self.src.len()))
        };
        if reg(a) == reg(b) {
            return a < b;
        }
        self.src_pos(a) < self.src_pos(b)
    }

    /// The source position `pos` stands for (a fragment's origin, else the call site).
    pub fn src_pos(&self, mut pos: u32) -> u32 {
        for _ in 0..4096 {
            if pos < self.src_len {
                return pos;
            }
            let (to, em) = self.tables(pos);
            match origin_of(to, pos) {
                Some(o) => pos = o,
                None => match region_of(em, pos) {
                    Some(c) => pos = c,
                    None => return pos,
                },
            }
        }
        pos
    }
    pub fn diagnostic_pos(&self, mut pos: u32) -> u32 {
        if self.token_input { return self.source_span(pos).lo; }
        for _ in 0..4096 {
            if pos < self.src_len { break; }
            match region_of(self.tables(pos).1, pos) {
                Some(p) if p != pos => pos = p,
                _ => break,
            }
        }
        pos.min(self.src_len)
    }

    /// `diagnostic_pos` for many positions asked in rising order (a file's tokens in order).
    pub fn diagnostic_positions(&self) -> DiagnosticPositions<'_> { DiagnosticPositions { file: self, regions: None } }

    pub fn diagnostic_span(&self, pos: u32) -> (u32, u32) {
        let span = self.source_span(pos);
        (span.lo, span.hi)
    }

    fn legacy_diagnostic_span(&self, pos: u32) -> (u32, u32) {
        let lo = if self.token_input { pos.min(self.src_len) } else { self.diagnostic_pos(pos) };
        if self.toks.is_sparse() && !self.token_input {
            if lo < self.src_len {
                let auth = &self.src[..self.src_len as usize];
                let idx = lo as usize;
                let line_lo = auth[..idx].iter().rposition(|&b| b == b'\n').map_or(0, |k| k + 1);
                let line_hi = auth[idx..].iter().position(|&b| b == b'\n').map_or(auth.len(), |k| idx + k);
                // Only take the single-line lex fast path when no block comment or raw-string
                // delimiter appears on the line (which could span across line boundaries).
                let line = &auth[line_lo..line_hi];
                let simple = !line.windows(2).any(|w| w == b"/*" || w == b"*/")
                    && !line.contains(&b'"');
                if simple {
                    let mut toks = Vec::new();
                    if crate::lexer::lex(line, self.edition, &mut toks).is_ok() {
                        let rel = (idx - line_lo) as u32;
                        let i = toks.partition_point(|t| t.lo <= rel);
                        if let Some(t) = i.checked_sub(1).and_then(|i| toks.get(i)) {
                            if t.kind != T::Eof && rel < t.hi {
                                let hi = (line_lo as u32 + t.hi).min(self.src_len);
                                return (lo, hi);
                            }
                        }
                        return (lo, lo);
                    }
                }
            } else {
                return (lo, lo);
            }
        }
        // the token holding lo: the last one starting at or before it (tokens are in position
        // order and do not overlap; a scan of every token per lookup made each warm closure
        // identity check linear in its file)
        let i = self.toks.partition_point(|t| t.lo <= lo);
        match i.checked_sub(1).and_then(|i| self.toks.get(i)).filter(|t| lo < t.hi && t.hi <= self.src_len) {
            // a skeleton lex's body: the token of the body lexed alone
            Some(t) if t.kind == T::LazyBody => {
                let mut toks = Vec::new();
                if crate::lexer::lex_keep_shebang(&self.src[t.lo as usize..t.hi as usize], self.edition, &mut toks).is_err() {
                    return (lo, lo);
                }
                let rel = lo - t.lo;
                let k = toks.partition_point(|b| b.lo <= rel);
                match k.checked_sub(1).map(|k| toks[k]).filter(|b| b.kind != T::Eof && rel < b.hi) {
                    Some(b) => (lo, b.hi + t.lo), None => (lo, lo),
                }
            }
            Some(t) => (lo, t.hi), None => (lo, lo),
        }
    }

    /// Line and column of a position; positions inside macro expansions map to the call site
    /// (line!() and locations; a diagnostic maps its position first: lint_pos).
    pub fn line_col(&self, pos: u32) -> (usize, usize) {
        if self.token_input {
            let span = self.source_span(pos);
            if span.file != 0 {
                return self.sources.as_ref().expect("token file sources").get(span.file).expect("validated source").line_col(span.lo);
            }
        }
        let pos = self.diagnostic_pos(pos);
        // binary search over line starts (errors are reported by the thousand on a cold graph)
        let starts = self.line_starts.get_or_init(|| crate::source::line_starts(&self.src[..self.src_len as usize]));
        let pos = pos.min(self.src_len);
        let line = match starts.binary_search(&pos) {
            Ok(i) => i,
            Err(i) => i - 1,
        };
        (line + 1, (pos - starts[line]) as usize + 1)
    }

    /// The line and column that line!() and the locations code passes and panics with name for a
    /// position: line_col, counted in a region copied from another text from where it came from
    /// (LineOrigins). Diagnostics stay at line_col, which names the text that was parsed.
    pub fn location(&self, pos: u32) -> (usize, usize) {
        let here = self.line_col(pos);
        if self.line_origins.0.is_empty() || self.token_input { return here; }
        self.line_origins.locate(self.diagnostic_pos(pos).min(self.src_len), here, |p| self.line_col(p).0)
    }

    #[inline]
    /// An identifier's name: a raw identifier without its `r#` (`r#in` names `in`, as in rustc).
    pub fn text(&self, id: Ident) -> &str {
        let s = std::str::from_utf8(self.bytes(id.lo, id.hi)).unwrap_or("?");
        s.strip_prefix("r#").unwrap_or(s)
    }
    #[inline]
    pub fn seg_text(&self, seg: PathSeg) -> &str {
        self.text(self.ast.seg_name(seg))
    }
    /// A lifetime's name: a raw lifetime `'r#a` names `'a` (rustc_ast Ident: the raw flag is not part
    /// of the name; `'r#static` is `'static`).
    pub fn lifetime_text(&self, id: Ident) -> std::borrow::Cow<'_, str> {
        let s = std::str::from_utf8(self.bytes(id.lo, id.hi)).unwrap_or("?");
        match s.strip_prefix("'r#") {
            Some(rest) => std::borrow::Cow::Owned(format!("'{}", rest)),
            None => std::borrow::Cow::Borrowed(s),
        }
    }
    pub fn tok_text(&self, i: u32) -> &str {
        if !self.src.is_materialized() && (i as usize) < self.toks.len() {
            if let Some(s) = self.toks.attr_head_text(i as usize) {
                return s;
            }
        }
        let t = self.tok(i);
        std::str::from_utf8(self.bytes(t.lo, t.hi)).unwrap_or("?")
    }
}

/// Parser::delim_tt over a kind column: the index of the delimiter closing `open` (whose
/// contents start at `from`), or where and why the tokens do not close it. Jumps from delimiter
/// to delimiter (lexer::next_delim_or_eof), as the token-by-token walk would stop.
fn delim_close(kinds: &[T], open: T, from: usize) -> Result<usize, (usize, &'static str)> {
    let mut open_inner: Vec<T> = Vec::new();
    let mut i = from;
    loop {
        i = crate::lexer::next_delim_or_eof(kinds, i);
        let Some(&k) = kinds.get(i) else { return Err((kinds.len().saturating_sub(1), "unbalanced delimiters")) };
        match k {
            T::OpenParen | T::OpenBracket | T::OpenBrace => open_inner.push(k),
            T::CloseParen | T::CloseBracket | T::CloseBrace => {
                let inner = open_inner.pop();
                let opener = inner.unwrap_or(open);
                if !matches!((opener, k), (T::OpenParen, T::CloseParen) | (T::OpenBracket, T::CloseBracket) | (T::OpenBrace, T::CloseBrace)) {
                    return Err((i, "mismatched closing delimiter"));
                }
                if inner.is_none() { return Ok(i); }
            }
            _ => return Err((i, "unbalanced delimiters")),
        }
        i += 1;
    }
}

pub fn parse_owned(sess: &std::sync::Arc<crate::Session>, src: Vec<u8>, edition: u16) -> Result<ParsedFile, (u32, String)> {
    parse_owned_ctx(sess, src, None, edition, None, "", None, false).map(|r| r.0)
}

/// Parses `src` (with its tokens when lexed already). With a macro scope, `macro_rules!` and
/// the built-in macros expand (the file context `bctx` is what built-ins need, builtins.rs);
/// the scope's definitions and lookups come back with the file.
pub fn parse_owned_ctx(sess: &std::sync::Arc<crate::Session>, src: Vec<u8>, pre: Option<crate::lexer::LexToks>, edition: u16, macros: Option<crate::macros::MacroScope>, krate: &str, bctx: Option<std::rc::Rc<crate::builtins::FileCtx>>, lazy: bool) -> Result<(ParsedFile, Option<crate::macros::MacroUse>), (u32, String)> {
    parse_owned_lexed(sess, src, pre, edition, macros, krate, bctx, lazy, None, None, false).map_err(|(s, m)| (s.lo, m))
}

/// Parse a complete Rust module from tokens, without re-lexing generated Rust text. The
/// registry supplies the original source snapshot for `path` and every nonzero Span.file.
/// Span.file zero refers to `path`. The path's suffix never enables dialect grammar here.
/// Errors already carry authored source spans; Program::parse_diagnostic formats them.
pub fn parse_token_stream(stream: crate::pm_tokens::TokenStream, path: &str, edition: u16,
    macros: Option<crate::macros::MacroScope>, ctx: std::rc::Rc<crate::builtins::FileCtx>,
    sources: std::sync::Arc<SourceRegistry>, lazy: bool,
) -> Result<(ParsedFile, Option<crate::macros::MacroUse>), (SourceSpan, String)> {
    let input = crate::builtins::Expansion::from_stream(&stream, edition).map_err(|m| (SourceSpan::default(), m))?;
    parse_token_input(input, path, edition, macros, ctx, sources, lazy)
}

/// The same entry with the flattened token input retained by the preload scan.
pub fn parse_token_input(input: crate::builtins::Expansion, path: &str, edition: u16,
    macros: Option<crate::macros::MacroScope>, ctx: std::rc::Rc<crate::builtins::FileCtx>,
    sources: std::sync::Arc<SourceRegistry>, lazy: bool,
) -> Result<(ParsedFile, Option<crate::macros::MacroUse>), (SourceSpan, String)> {
    let own = sources.get(sources.source_id(path)).map_err(|m| (SourceSpan::default(), m))?;
    if ctx.path != path { return Err((SourceSpan::default(), "token file context path differs from source path".into())); }
    // Validate once per source, not once per output token. Invalid IDs must not silently
    // become offsets in the current file, including when tokens come from another worker.
    let mut snapshots = crate::fxhash::HashMap::default();
    snapshots.insert(0, own.clone());
    for origin in &input.origins {
        let span = origin.source;
        let source = match snapshots.entry(span.file) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => e.insert(sources.get(span.file).map_err(|m| (span, m))?),
        };
        if span.lo > span.hi || span.hi as usize > source.src.len() {
            return Err((span, format!("token span outside source snapshot: {}", source.path)));
        }
    }
    parse_owned_input(&ctx.cfg.session, own.src.to_vec(), None, edition, macros, &ctx.krate, Some(ctx.clone()), lazy, Some(input), Some(sources))
}

/// Whether a file may make a pure built-in macro name another macro anywhere in it: then its
/// skeleton lex is not used (parse_owned_input). `#[no_implicit_prelude]` or a `macro_rules!` of
/// such a name, read from the text alone. A definition or import the crate's scope holds for one
/// is the parse's question (Parser::can_defer_lazy), asked only of a body that calls a macro, so
/// a file whose bodies call none records no lookup of those names (its MacroUse is the full lex's).
fn skeleton_shadowed(src: &[u8]) -> bool {
    fn find(h: &[u8], from: usize, n: &[u8]) -> Option<usize> {
        let mut i = from;
        while let Some(k) = h.get(i..)?.iter().position(|&b| b == n[0]) {
            i += k;
            if h[i..].starts_with(n) { return Some(i); }
            i += 1;
        }
        None
    }
    if find(src, 0, b"no_implicit_prelude").is_some() {
        return true;
    }
    let mut at = 0;
    while let Some(i) = find(src, at, b"macro_rules") {
        at = i + 11;
        let mut j = at;
        let skip = |j: &mut usize| while *j < src.len() && src[*j].is_ascii_whitespace() { *j += 1; };
        skip(&mut j);
        if src.get(j) != Some(&b'!') { continue; }
        j += 1;
        skip(&mut j);
        if src[j..].starts_with(b"r#") { j += 2; }
        let e = j + src[j..].iter().take_while(|b| b.is_ascii_alphanumeric() || **b == b'_').count();
        if crate::skip_body::PURE_EXPR_BUILTINS.iter().any(|n| n.as_bytes() == &src[j..e]) {
            return true;
        }
    }
    false
}

/// RELAX_SKELETON_VERIFY=1: every skeleton-lexed file parses again from its full lex and both
/// parses, their lazily parsed bodies included, are compared (verify_lazy_parse). Not
/// RELAX_LAZY_VERIFY: that is the demand outline's verifier (`RuntimeOptions::lazy_verify`).
pub fn skeleton_verify() -> bool {
    *SKELETON_VERIFY.get_or_init(|| std::env::var("RELAX_SKELETON_VERIFY").is_ok_and(|v| v == "1"))
}
/// skeleton_verify's reading of RELAX_SKELETON_VERIFY (read again by the next run)
static SKELETON_VERIFY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// RELAX_SKELETON_VERIFY: a file's skeleton parse `skel` against its full lex's parse `full`.
/// Where the full lex's parse fails, the skeleton's may only have deferred the failing body:
/// one of its lazily parsed bodies (parse_part) must fail with that same error.
fn verify_skeleton_against_full(path: &str, skel: &ParsedFile, full: Result<ParsedFile, (SourceSpan, String)>, cfg: &crate::cfg::CfgSet) {
    let e = match full {
        Ok(full) => return verify_lazy_parse(path, skel, &full, cfg),
        Err(e) => e,
    };
    let (l, c) = skel.line_col(e.0.lo);
    let expected = format!("{path}:{l}:{c}: {}", e.1);
    let deferred = skel.lazy.is_some() && {
        let (part, _) = parse_part(skel, cfg);
        (0..skel.ast.items.len() as u32).any(|i| part.bodies.get(i).is_some_and(|r| r.err().as_deref() == Some(expected.as_str())))
    };
    assert!(deferred, "RELAX_SKELETON_VERIFY {path}: the skeleton parse succeeds, the full lex's fails and no deferred body fails alike: {e:?}");
}

/// RELAX_SKELETON_VERIFY: a skeleton-lexed file's parse (`skel`) against its full lex's (`full`):
/// the same items at the same places, every fn body at the same bytes, and every body parsed
/// alike, those both parses deferred parsed by parse_part (the same answer or error, the same
/// expressions and patterns at the same places), with the same gated syntax. A body only the full
/// lex's parse did eagerly is compared by its place and its success.
pub fn verify_lazy_parse(path: &str, skel: &ParsedFile, full: &ParsedFile, cfg: &crate::cfg::CfgSet) {
    let (a, b) = (&skel.ast, &full.ast);
    assert_eq!(a.items.len(), b.items.len(), "RELAX_SKELETON_VERIFY {path}: item count");
    let body_span = |pf: &ParsedFile, it: &Item| match &it.kind {
        ItemKind::Fn(sig, body, _) => match (body.get(), pf.ast.fn_sig(*sig).lazy_body.get()) {
            (Some(bk), _) => Some((pf.ast.block(bk).lo, pf.ast.block(bk).hi, false)),
            (None, Some(r)) => Some((pf.tok(r.lo - 1).lo, pf.tok(r.hi).hi, true)),
            _ => None,
        },
        _ => None,
    };
    let parts = |pf: &ParsedFile| pf.lazy.as_ref().map(|_| parse_part(pf, cfg));
    let (pa, pb) = (parts(skel), parts(full));
    let body = |part: &Option<(FilePart, Ast)>, i: usize| part.as_ref().and_then(|(fp, _)| fp.bodies.get(i as u32));
    let exprs = |ast: &Ast, r: [u32; 4]| ((r[0]..r[1]).map(|e| ast.expr_span(crate::ast::ExprId(e))).collect::<Vec<_>>(), r[3] - r[2]);
    for (i, (x, y)) in a.items.iter().zip(b.items.iter()).enumerate() {
        assert_eq!((x.lo, x.hi, x.name.lo, x.name.hi, std::mem::discriminant(&x.kind)), (y.lo, y.hi, y.name.lo, y.name.hi, std::mem::discriminant(&y.kind)),
            "RELAX_SKELETON_VERIFY {path}: item {i}");
        let (sx, sy) = (body_span(skel, x), body_span(full, y));
        assert_eq!(sx.map(|s| (s.0, s.1)), sy.map(|s| (s.0, s.1)), "RELAX_SKELETON_VERIFY {path}: item {i} body bytes");
        let (Some(sx), Some(sy)) = (sx, sy) else { continue };
        if !sx.2 { continue; }
        let rx = body(&pa, i).unwrap_or_else(|| panic!("RELAX_SKELETON_VERIFY {path}: item {i}: no lazily parsed body"));
        if !sy.2 {
            assert!(rx.is_ok(), "RELAX_SKELETON_VERIFY {path}: item {i}: the full lex parses the body eagerly, the skeleton's fails: {rx:?}");
            continue;
        }
        let ry = body(&pb, i).unwrap_or_else(|| panic!("RELAX_SKELETON_VERIFY {path}: item {i}: the full lex has no lazily parsed body"));
        match (rx, ry) {
            (Ok((bx, ex)), Ok((by, ey))) => {
                let (ax, ay) = (&pa.as_ref().unwrap().1, &pb.as_ref().unwrap().1);
                assert_eq!((ax.block(bx).lo, ax.block(bx).hi), (ay.block(by).lo, ay.block(by).hi), "RELAX_SKELETON_VERIFY {path}: item {i} block");
                assert_eq!(exprs(ax, ex), exprs(ay, ey), "RELAX_SKELETON_VERIFY {path}: item {i} expressions and patterns");
            }
            (x, y) => assert_eq!(x.err(), y.err(), "RELAX_SKELETON_VERIFY {path}: item {i} body"),
        }
    }
    let gated = |pf: &ParsedFile, part: &Option<(FilePart, Ast)>| {
        let mut g: Vec<(&'static str, u32)> = pf.ast.gated_syntax().to_vec();
        if let Some((_, ast)) = part { g.extend_from_slice(ast.gated_syntax()); }
        g.sort_unstable();
        g
    };
    assert_eq!(gated(skel, &pa), gated(full, &pb), "RELAX_SKELETON_VERIFY {path}: gated syntax");
}

/// Why a parse attempt gave up: an error, or a skeleton lex it cannot use (the source back).
enum Attempt {
    Failed((SourceSpan, String)),
    Skeleton(Vec<u8>),
}

/// A file's parse (source_context::Context::parse_input). With no tokens given, a lazy parse in
/// a macro scope and file context lexes the file as a skeleton (W2.3a: `lexer::lex_skeleton_soa`,
/// the preload's lex), so a direct parse (`makepad check`, a live reload, a reparse) defers the
/// bodies the preload's would.
pub(crate) fn parse_owned_input(sess: &std::sync::Arc<crate::Session>, src: Vec<u8>, pre: Option<crate::lexer::LexToks>, edition: u16, macros: Option<crate::macros::MacroScope>, krate: &str, bctx: Option<std::rc::Rc<crate::builtins::FileCtx>>, lazy: bool,
    input: Option<crate::builtins::Expansion>, sources: Option<std::sync::Arc<SourceRegistry>>,
) -> Result<(ParsedFile, Option<crate::macros::MacroUse>), (SourceSpan, String)> {
    parse_owned_lexed(sess, src, pre, edition, macros, krate, bctx, lazy, input, sources, true)
}

/// Whether parse_owned_lexed would keep a skeleton lex of a file (`src`) in this parse.
fn skeleton_usable(src: &[u8], macros: &Option<crate::macros::MacroScope>, bctx: &Option<std::rc::Rc<crate::builtins::FileCtx>>, lazy: bool) -> bool {
    lazy && macros.is_some() && bctx.is_some() && !skeleton_shadowed(src)
}

/// parse_owned_input; `auto_skeleton`: a parse with no tokens given lexes a skeleton where one is usable.
fn parse_owned_lexed(sess: &std::sync::Arc<crate::Session>, src: Vec<u8>, mut pre: Option<crate::lexer::LexToks>, edition: u16, macros: Option<crate::macros::MacroScope>, krate: &str, bctx: Option<std::rc::Rc<crate::builtins::FileCtx>>, lazy: bool,
    input: Option<crate::builtins::Expansion>, sources: Option<std::sync::Arc<SourceRegistry>>, auto_skeleton: bool,
) -> Result<(ParsedFile, Option<crate::macros::MacroUse>), (SourceSpan, String)> {
    let failed = |a: Attempt| match a {
        Attempt::Failed(e) => e,
        Attempt::Skeleton(_) => unreachable!("a full lex has no lazy bodies"),
    };
    let mut usable = None;
    if auto_skeleton && input.is_none() && pre.is_none() {
        let u = skeleton_usable(&src, &macros, &bctx, lazy);
        usable = Some(u);
        if u {
            let _timing = crate::parse_work::time(0);
            // (a lex error is the full lex's: the parse below lexes the file again and reports it;
            // a lex with no lazy body is the full lex)
            pre = crate::lexer::lex_skeleton_soa(&src, edition).ok();
        }
    }
    // A skeleton lex (W2.3a) parses only where each of its lazy bodies stays one token: a lazy
    // parse with a macro scope, in a file that cannot shadow a pure built-in macro.
    if input.is_none() && pre.as_ref().is_some_and(|t| t.kinds.contains(&T::LazyBody)) {
        if !usable.unwrap_or_else(|| skeleton_usable(&src, &macros, &bctx, lazy)) {
            pre = None;
        } else {
            let retry = macros.clone();
            let oracle = skeleton_verify().then(|| (macros.clone(), src.clone()));
            match parse_owned_attempt(sess, src, pre, edition, macros, krate, bctx.clone(), lazy, None, sources.clone()) {
                Ok(r) => {
                    if let (Some((m, text)), Some(c)) = (oracle, &bctx) {
                        let full = parse_owned_attempt(sess, text, None, edition, m, krate, Some(c.clone()), lazy, None, sources).map_err(failed);
                        verify_skeleton_against_full(&c.path, &r.0, full.map(|f| f.0), &c.cfg);
                    }
                    return Ok(r);
                }
                Err(Attempt::Failed(e)) => {
                    if let (true, Some(c)) = (skeleton_verify(), &bctx) {
                        eprintln!("RELAX_SKELETON_VERIFY {}: skeleton parse error {e:?}", c.path);
                    }
                    return Err(e);
                }
                Err(Attempt::Skeleton(src)) => {
                    return parse_owned_attempt(sess, src, None, edition, retry, krate, bctx, lazy, None, sources).map_err(failed);
                }
            }
        }
    }
    parse_owned_attempt(sess, src, pre, edition, macros, krate, bctx, lazy, input, sources).map_err(failed)
}

fn parse_owned_attempt(sess: &std::sync::Arc<crate::Session>, mut src: Vec<u8>, pre: Option<crate::lexer::LexToks>, edition: u16, macros: Option<crate::macros::MacroScope>, krate: &str, bctx: Option<std::rc::Rc<crate::builtins::FileCtx>>, lazy: bool,
    input: Option<crate::builtins::Expansion>, sources: Option<std::sync::Arc<SourceRegistry>>,
) -> Result<(ParsedFile, Option<crate::macros::MacroUse>), Attempt> {
    let sources = Some(sources.unwrap_or_default());
    let src_len = src.len() as u32;
    let token_input = input.is_some();
    let line_origins = bctx.as_ref().map(|c| c.line_origins.clone()).unwrap_or_default();
    let fail = |pos: u32, msg: String| Attempt::Failed((SourceSpan { file: 0, lo: pos, hi: pos }, msg));
    let (toks, authored_n, authored_patches, ast, ext, exp_map, tok_origin, token_origins, rules_exp, body_origin, meta_origin, pm_editions, used, lazy, skeleton_lex, lazy_flags) = {
        let mut toks = if token_input { crate::lexer::LexToks::default() } else { match pre {
            Some(t) => t,
            None => {
                let _timing = crate::parse_work::time(0);
                let mut toks = crate::lexer::LexToks::with_capacity(src.len() / 4);
                crate::lexer::lex_soa(&src, edition, &mut toks).map_err(|e| fail(e.pos, e.msg.to_string()))?;
                toks
            }
        }};
        let lowers = if token_input { Vec::new() } else {
            crate::lexer::validate_file_soa(&src, &toks, edition).map_err(|e| fail(e.pos, e.msg.to_string()))?
        };
        let skeleton_lex = !token_input && toks.kinds.contains(&T::LazyBody);
        let mut lazy_meta = std::mem::take(&mut toks.lazy_meta);
        if skeleton_lex && lazy_meta.is_empty() {
            // tokens that came without their flags (a token image): each body scanned once here,
            // for the parse (Parser::lazy_flag_at) and the file's lazy_flags alike
            lazy_meta = (0..toks.len()).filter(|&i| toks.kind_at(i) == T::LazyBody).map(|i| {
                let open = toks.span_at(i - 1).lo as usize;
                let flags = crate::skip_body::simd_skip_body(&src, open, edition).map_or(u16::MAX, |m| m.flags);
                crate::lexer::LazyBodyTok { tok_idx: i as u32, flags }
            }).collect();
        }
        let mut p = Parser::new(sess, &src, toks, edition);
        p.lazy_meta = lazy_meta;
        p.lit_errs.extend(lowers.into_iter().map(|e| (e.pos, e.msg.into_owned())));
        if let Some(input) = input {
            p.ext = input.text.into_bytes().into();
            let mut toks = crate::lexer::LexToks::with_capacity(input.toks.len() + 1);
            for t in input.toks { toks.push(t.kind, t.lo + src_len, t.hi + src_len); }
            p.toks = toks.into();
            let end = src_len + p.ext.len() as u32;
            p.toks.push(Tok { kind: T::Eof, lo: end, hi: end });
            p.token_origins = input.origins.into_iter().map(|o| o.shifted(src_len)).collect::<Vec<_>>().into();
            // EOF has no spelling, but syntax errors at EOF retain the final authored span.
            let source = p.token_origins.last().map_or(SourceSpan::default(), |o| o.source);
            p.token_origins.push(TokenOrigin { lo: end, hi: end, source });
        }
        p.token_input = token_input;
        p.sources = sources.clone();
        p.macros = macros;
        p.krate = krate.to_string();
        p.lazy_auto = lazy && bctx.is_some() && p.macros.is_some();
        p.bctx = bctx;
        let parsed = { let _timing = crate::parse_work::time(1); p.parse_file() };
        if p.skeleton_fallback {
            drop(p);
            return Err(Attempt::Skeleton(src));
        }
        if let Err(e) = parsed {
            if token_input { return Err(Attempt::Failed((p.source_span(e.pos), e.msg))); }
            // rustc pairs up a file's delimiters before anything parses: where this parser ran out
            // of tokens says nothing about where the brace went
            if let Some((pos, msg)) = crate::delims::delimiter_error(&src, (0..p.toks.len()).map(|i| p.toks.at(i))) {
                return Err(fail(pos, msg));
            }
            // an error inside an expansion is reported where rustc does (authored_pos), and the
            // file's own end is none, though the first expansion's text starts at that same position
            let at_end = e.pos == src_len && p.toks.kind_at(p.pos) == T::Eof && p.toks.lo_at(p.pos) == src_len;
            let pos = if at_end { e.pos } else { p.parse_error_pos(e.pos) };
            return Err(fail(pos, e.msg));
        }
        if let Some(&(pos, ref msg)) = p.lit_errs.first() {
            return Err(fail(pos, msg.clone()));
        }
        let s2_fmt = p.macros.as_ref().map_or(false, |m| m.table.s2_fmt);
        let skipped = p.ast.items.iter().any(|it| matches!(&it.kind, ItemKind::Fn(sig, body, _) if body.is_none() && p.ast.fn_sig(*sig).lazy_body.is_some()));
        let lazy = FileLazy::new(p.bctx.as_ref().filter(|_| p.lazy_auto && skipped).map(|c| {
            let ctx = LazyCtx { krate: c.krate.clone(), path: c.path.clone(), module_path: c.module_path.clone(),
                mods: std::mem::take(&mut p.lazy_mods), s2_fmt };
            Box::new(LazyBodyCtx { ctx, env: c.env.clone() })
        }));
        let (authored_n, authored_patches) = if token_input { (0, Box::default()) } else { p.toks.take_authored_patches() };
        let lazy_flags: Box<[(u32, u16)]> = if !skeleton_lex { Box::default() } else {
            p.lazy_meta.iter().map(|m| (m.tok_idx, m.flags)).collect()
        };
        (p.toks.into_packed(), authored_n, authored_patches, p.ast, p.ext.into_own(), p.exp_map.into_own(), p.tok_origin.into_own(), p.token_origins.into_own(), p.rules_exp.into_own(), p.body_origin.into_own(), p.meta_origin.into_own(), p.pm_editions.into_own(), p.macros.map(|m| m.finish()), lazy, skeleton_lex, lazy_flags)
    };
    src.reserve_exact(ext.len());
    src.extend_from_slice(&ext);
    let mut pf = ParsedFile { src: src.into(), toks: toks.into(), authored_n, authored_patches, ast, edition, exp_map: Table::from_rows(&exp_map), line_starts: std::sync::OnceLock::new(), src_len, source_hash: Default::default(), numbering: Default::default(), tok_origin: Table::from_rows(&tok_origin), token_origins: Table::from_rows(&token_origins), token_input, sources: FileSources::Ready(sources), rules_exp: Table::from_rows(&rules_exp), body_origin: Table::from_rows(&body_origin), meta_origin: Table::from_rows(&meta_origin), pm_editions: Table::from_rows(&pm_editions), lazy, part: Default::default(), impl_heads: std::sync::OnceLock::new(), image: None, sink: None, line_origins, skeleton_lex, lazy_flags: LazyFlags::Owned(lazy_flags) };
    pf.shrink();
    Ok((pf, used))
}

/// RELAX_LAZY_STATS=1 (measurement): per fn body parsed, whether a lazy parse could skip it;
/// [n, arena bytes, nested bytes] for skippable bodies, then for the others
pub static LAZY_STATS: [std::sync::atomic::AtomicU64; 18] = [const { std::sync::atomic::AtomicU64::new(0) }; 18];
/// RELAX_LAZY_STATS: the macros that kept bodies eager (`other macro`), by name
pub static LAZY_MACROS: relax_session::sync::Mutex<std::collections::BTreeMap<String, u64>> = relax_session::sync::Mutex::new(std::collections::BTreeMap::new());
/// RELAX_LAZY_STATS: what made a file's skipped bodies parse (type-check origin, thread)
pub static LAZY_WHY_PARSED: relax_session::sync::Mutex<std::collections::BTreeMap<String, u64>> = relax_session::sync::Mutex::new(std::collections::BTreeMap::new());
/// why a body is parsed at load (Parser::body_outline)
pub const LAZY_WHY: [&str; 9] = ["skippable", "macro output", "item inside", "macro_rules call", "array length", "fragment", "other macro", "no macro scope", "literal error"];

fn lazy_stats_on() -> bool {
    static E: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *E.get_or_init(|| std::env::var_os("RELAX_LAZY_STATS").is_some())
}

/// RELAX_LAZY_BODIES (default on for `makepad run`; 0: off): fn bodies a later parse can do
/// alone are skipped at load and parsed on the first need (ParsedFile::part). Set by the run
/// driver before loading.
pub static LAZY_AUTO: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn lazy_auto() -> bool {
    LAZY_AUTO.load(std::sync::atomic::Ordering::Relaxed)
}

/// Lazily parsed bodies: files whose skipped bodies were parsed, and those bodies
pub static LAZY_PARSED: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// The tokens a skeleton lex's `T::LazyBody` at token `lazy` of `pf` stands for: its `{`, its
/// body lexed alone (file positions), its `}` and a closing `Eof`; and its literals' lowering
/// errors (lexer::validate_file_soa's for these tokens). Err: the body's first lexical error.
fn lazy_body_tokens(pf: &ParsedFile, lazy: u32) -> Result<(Vec<Tok>, Vec<(u32, String)>), (u32, String)> {
    let t = pf.tok(lazy);
    let (open, close) = (pf.tok(lazy - 1), pf.tok(lazy + 1));
    let body = &pf.src[t.lo as usize..t.hi as usize];
    let mut lexed = crate::lexer::LexToks::with_capacity(body.len() / 4 + 1);
    crate::lexer::lex_soa_keep_shebang(body, pf.edition, &mut lexed).map_err(|e| (e.pos + t.lo, e.msg.into_owned()))?;
    let (err, lowers) = crate::lexer::validate_body_soa(body, &lexed, pf.edition, t.lo);
    if let Some(e) = err {
        return Err((e.pos, e.msg.into_owned()));
    }
    let mut toks = Vec::with_capacity(lexed.len() + 2);
    toks.push(open);
    toks.extend((0..lexed.len() - 1).map(|i| { let s = lexed.span_at(i); Tok { kind: lexed.kind_at(i), lo: s.lo + t.lo, hi: s.hi + t.lo } }));
    toks.push(close);
    toks.push(Tok { kind: T::Eof, lo: close.hi, hi: close.hi });
    Ok((toks, lowers))
}

/// Parses every fn body `pf`'s load skipped (in item order) as the load would have: the same
/// file context, built-in macros only (see Parser::body_outline), then cfg-strips them.
/// The part and its AST (continuing the file's last AST part's ids); the caller publishes both.
pub fn parse_part(pf: &ParsedFile, cfg: &crate::cfg::CfgSet) -> (FilePart, Ast) {
    let sess = &cfg.session;
    let _mem = crate::memstat::tag(crate::memstat::Tag::ParseLazy);
    let ctx = pf.lazy.as_ref().expect("parse_part: the file skipped no body");
    // the file's only part: it continues the file's own arrays
    assert!(pf.part.get().is_none(), "parse_part: the file's bodies are already parsed");
    // as at the load: the file's own text, its expansions as the parser's `ext` (line!/column!
    // and spans of macro output map through them to call sites), its tokens and expansion
    // tables -- all read in place; the parse keeps only what its own expansions append
    let n_src = pf.src_len as usize;
    let mut p = Parser::new(sess, &pf.src[..n_src], &*pf.toks, pf.edition);
    p.ext = lazy_bodies::Seg::on(&pf.src[n_src..]);
    p.exp_map = OSeg::on(&pf.exp_map);
    p.tok_origin = OSeg::on(&pf.tok_origin);
    p.token_origins = OSeg::on(&pf.token_origins);
    p.rules_exp = OSeg::on(&pf.rules_exp);
    p.body_origin = OSeg::on(&pf.body_origin);
    p.meta_origin = OSeg::on(&pf.meta_origin);
    p.pm_editions = OSeg::on(&pf.pm_editions);
    let mut table = crate::macros::MacroTable::default();
    table.s2_fmt = ctx.s2_fmt;
    p.macros = Some(crate::macros::MacroScope::new(std::sync::Arc::new(table)));
    p.lazy_part = true;
    // the load's expansion tables (built-ins read call sites through them: line!() in macro
    // output); the part keeps only what its own expansions add
    p.token_input = pf.token_input;
    p.sources = pf.sources.clone();
    let mut ast_tail = &pf.ast;
    while let Some(next) = ast_tail.part.get() { ast_tail = next; }
    p.ast.set_base(ast_tail.ends());
    let (n_ext, n_toks, n_rules) = (pf.src.len() - n_src, pf.toks.len(), pf.rules_exp.len());
    p.krate = ctx.krate.clone();
    let mut bctx = crate::builtins::FileCtx::new(&ctx.krate, &ctx.path, &ctx.module_path, cfg).with_env(ctx.env.clone());
    bctx.line_origins = pf.line_origins.clone();
    p.bctx = Some(std::rc::Rc::new(bctx));
    let mut bodies = Vec::new();
    let mut roots = Vec::new();
    for (ii, it) in pf.ast.items.iter().enumerate() {
        let s = match &it.kind {
            ItemKind::Fn(sig, body, _) if body.is_none() => pf.ast.fn_sig(*sig),
            _ => continue,
        };
        let Some(r) = s.lazy_body.get() else { continue };
        if bodies.is_empty() { crate::why::event("parse-bodies", &ctx.path, 0, "", None); }
        if crate::why::enabled() {
            let name = String::from_utf8_lossy(pf.bytes(it.name.lo, it.name.hi));
            crate::why::event("parse-body", &ctx.path, pf.line_col(it.lo).0, &format!("{name} [item:{ii}]"), None);
        }
        p.mod_stack.clear();
        if let Some((_, names)) = ctx.mods.iter().find(|m| m.0 == r.lo) { p.mod_stack.extend_from_slice(names); }
        p.pos = r.lo as usize - 1;
        let e0 = p.ast.ends();
        p.hole_body = !s.konst && !s.asyncness && !pf.returns_impl(it.lo, pf.tok(r.lo - 1).lo);
        let lazy_tok = pf.tok(r.lo);
        if lazy_tok.kind == T::LazyBody {
            // a skeleton lex's body: lexed alone, validated as the file's validation would have
            // (its literals' lowering errors are the body's), and parsed past the part's tokens
            match lazy_body_tokens(pf, r.lo) {
                Ok((toks, lowers)) => {
                    p.pos = p.toks.len();
                    for t in toks { p.toks.push(t); }
                    p.lit_errs.clear();
                    p.lit_errs.extend(lowers);
                }
                Err((pos, msg)) => {
                    let (l, c) = pf.line_col(pos);
                    bodies.push((ii as u32, Err(format!("{}:{}:{}: {}", ctx.path, l, c, msg))));
                    continue;
                }
            }
        }
        let res = match p.block() {
            // a literal error outside the body's cfg-stripped parts (lift_lit_errs took those)
            Ok(_) if lazy_tok.kind == T::LazyBody && !p.lit_errs.is_empty() => {
                let (pos, msg) = p.lit_errs[0].clone();
                let (l, c) = pf.line_col(pos);
                Err(format!("{}:{}:{}: {}", ctx.path, l, c, msg))
            }
            Ok(b) => {
                let e1 = p.ast.ends();
                roots.push(b);
                Ok((b, [e0[0], e1[0], e0[1], e1[1]]))
            }
            Err(e) => {
                if p.token_input {
                    let span = p.source_span(e.pos);
                    let sources = p.sources.as_ref().expect("token file sources");
                    let id = if span.file == 0 { sources.source_id(&ctx.path) } else { span.file };
                    let source = sources.get(id).expect("validated source");
                    let (l, c) = source.line_col(span.lo);
                    Err(format!("{}:{}:{}: {}", source.path, l, c, e.msg))
                } else {
                    // through the part's own expansions too (pf's tables do not hold them yet)
                    let (l, c) = pf.line_col(p.parse_error_pos(e.pos).min(pf.src_len.saturating_sub(1)));
                    Err(format!("{}:{}:{}: {}", ctx.path, l, c, e.msg))
                }
            }
        };
        p.lit_errs.clear();
        bodies.push((ii as u32, res));
    }
    p.hole_body = false;
    if !p.ast.items.is_empty() {
        // body_outline let an item through: every body of the file fails loudly instead of
        // compiling against an item list that misses it
        let msg = format!("{}: a lazily parsed fn body defined an item (Relax bug; RELAX_LAZY_BODIES=0 works around it)", ctx.path);
        for b in bodies.iter_mut() {
            b.1 = Err(msg.clone());
        }
    }
    {
        let view = lazy_bodies::TokView::new(p.src, &p.toks, &p.ext);
        let src = view.src();
        crate::program::strip_cfg_nodes(&mut p.ast, src, cfg);
        for b in roots {
            crate::program::strip_body_block(&mut p.ast, src, cfg, b);
        }
    }
    let mut ast = std::mem::take(&mut p.ast);
    // what the part appended, exactly sized (it is never appended to again)
    fn exact<T>(mut v: Vec<T>) -> Vec<T> { v.shrink_to_fit(); v }
    let (toks, ext) = (p.toks.into_packed(), exact(p.ext.into_own()));
    let (exp_map, tok_origin, token_origins, rules_exp, body_origin, pm_editions) = (Table::from_rows(p.exp_map.own()), Table::from_rows(p.tok_origin.own()),
        Table::from_rows(p.token_origins.own()), Table::from_rows(p.rules_exp.own()), Table::from_rows(p.body_origin.own()), Table::from_rows(p.pm_editions.own()));
    ast.shrink();
    if lazy_stats_on() {
        let why = crate::clock::TYS_ORIGIN.with(|o| o.get());
        let th = std::thread::current().name().unwrap_or("?").trim_end_matches(char::is_numeric).to_string();
        *LAZY_WHY_PARSED.lock().unwrap().entry(format!("{} on {}", why, th)).or_insert(0) += 1;
    }
    if !bodies.is_empty() && !pf.parts().any(|p| !p.bodies.is_empty()) {
        LAZY_PARSED[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    LAZY_PARSED[1].fetch_add(bodies.len() as u64, std::sync::atomic::Ordering::Relaxed);
    (FilePart { src_base: (n_src + n_ext) as u32, tok_base: n_toks as u32, rules_base: n_rules as u32,
        rules_exp, body_origin, pm_editions,
        next: Default::default(), ext: ext.into(), toks, exp_map, tok_origin, token_origins, bodies: PartBodies::Parsed(bodies), image: None }, ast)
}

/// RELAX_LAZY_MACRO_OUTPUT=0: fn bodies in macro output (derives) stay eager.


#[cfg(test)]
mod diagnostic_tests {
    use super::*;

    // Exercise the same allocation routes as the compiler binary in the front library tests.
    #[global_allocator]
    static TEST_ALLOC: crate::memstat::Counting = crate::memstat::Counting;

    /// A file parse's own kind column (delim_tt's delimiter-to-delimiter jumps, body_outline's
    /// one-byte reads) answers as the token-by-token reads of a part parse's base do: at every
    /// delimiter of real sources and malformed ones, with and without macro fragment metadata,
    /// and for the bodies a whole lazy parse defers.
    #[test]
    fn soa_body_outline_and_delim_tt_parity_across_relax_sources() {
        let sess = &std::sync::Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        let sources: [&[u8]; 7] = [
            include_bytes!("lazy_bodies.rs"),
            include_bytes!("rs_outline.rs"),
            include_bytes!("surface.rs"),
            b"fn a() { let v = vec![1, 2]; assert!(v.len() > 1, \"{}\", v[0]); union U { x: u8 } }\nfn b() { macro m() {} }\nfn c() { std::println!(\"{}\", 1); x::y!(); }",
            b"fn d() { ( ] }\nfn e() { [ ( ) }",
            b"m! { a ) }\nfn f() { { } ",
            b"fn g() { #[cfg(test)] let x = 1; const N: usize = 2; [0; N]; }",
        ];
        let setup = |p: &mut Parser| {
            p.macros = Some(crate::macros::MacroScope::new(std::sync::Arc::new(crate::macros::MacroTable::default())));
            p.krate = "test".into();
            p.bctx = Some(std::rc::Rc::new(crate::builtins::FileCtx::new("test", "soa.rs", "test", &cfg)));
        };
        let outline = |o: BodyOutline| match o {
            BodyOutline::Deferred(r) => (0, r.lo, r.hi),
            BodyOutline::Eager(why) => (1, why as u32, 0),
            BodyOutline::Mismatched(pos) => (2, pos, 0),
        };
        for src in sources {
            let mut lex = crate::lexer::LexToks::default();
            crate::lexer::lex_soa(src, 2021, &mut lex).unwrap();
            let mut col = Parser::new(sess, src, lex.clone(), 2021);
            let mut row = Parser::new(sess, src, &lex, 2021);
            assert!(col.toks.own_kinds_slice().is_some() && row.toks.own_kinds_slice().is_none());
            setup(&mut col);
            setup(&mut row);
            let opens: Vec<usize> = (0..lex.len()).filter(|&i| matches!(lex.kinds[i], T::OpenParen | T::OpenBracket | T::OpenBrace)).collect();
            assert!(!opens.is_empty());
            for frags in [false, true] {
                if frags {
                    // fragment starts (as a macro expansion's metadata marks them): every 13th token
                    for i in (0..lex.len()).step_by(13) {
                        for p in [&mut col, &mut row] {
                            *p.frags.entry(lex.spans[i].lo).or_insert(0) |= STMT_START;
                            p.synth_parens.insert(lex.spans[i].lo);
                        }
                    }
                }
                for &i in &opens {
                    let tree = |p: &mut Parser| { p.pos = i; let r = p.delim_tt().map(|(d, r)| (d, r.lo, r.hi)).map_err(|e| (e.pos, e.msg)); (r, p.pos) };
                    assert_eq!(tree(&mut col), tree(&mut row), "delim_tt at token {i}");
                    if lex.kinds[i] == T::OpenBrace {
                        col.pos = i;
                        row.pos = i;
                        assert_eq!(outline(col.body_outline()), outline(row.body_outline()), "body_outline at token {i} (fragments: {frags})");
                    }
                }
            }
            // a whole lazy parse defers the same bodies
            let deferred = |toks: lazy_bodies::Toks<'_>| {
                let mut p = Parser::new(sess, src, toks, 2021);
                setup(&mut p);
                p.lazy_bodies = true;
                let r = p.parse_file().map_err(|e| (e.pos, e.msg));
                let bodies: Vec<(u32, u32)> = p.ast.fn_sigs.iter().filter_map(|s| s.lazy_body.get().map(|r| (r.lo, r.hi))).collect();
                (r, p.ast.items.len(), bodies)
            };
            let (a, b) = (deferred(lex.clone().into()), deferred((&lex).into()));
            assert_eq!(a, b, "lazy parse");
        }
    }

    #[test]
    fn nested_path_arguments_precede_their_enclosing_segments() {
        let session = std::sync::Arc::new(crate::Session::default());
        let src = b"outer::Mid<inner::Arg<Leaf>>::End";
        let mut toks = crate::lexer::LexToks::default();
        crate::lexer::lex_soa(src, 2021, &mut toks).unwrap();
        let mut p = Parser::new(&session, src, toks, 2021);
        let path = p.path(false).map_err(|e| e.msg).unwrap();
        assert_eq!(p.kind(), T::Eof);
        let names = |segs: &[PathSeg]| segs.iter().map(|s| p.seg_text(s)).collect::<Vec<_>>();
        assert_eq!(names(&p.ast.path_segs), ["Leaf", "inner", "Arg", "outer", "Mid", "End"]);
        assert_eq!(names(p.ast.segs(path.segs)), ["outer", "Mid", "End"]);
    }

    #[test]
    fn parser_scratch_reentrant_and_memsafe_burst_isolation() {
        use crate::zone_alloc as zone;
        // retire_all affects every thread's memos. Run the retirement in its own test process.
        const CHILD: &str = "RELAX_TEST_PARSER_SCRATCH";
        if std::env::var_os(CHILD).is_none() {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "parser::diagnostic_tests::parser_scratch_reentrant_and_memsafe_burst_isolation",
                    "--test-threads=1", "--nocapture"])
                .env(CHILD, "1").env("RELAX_COMPILER_ARENA", "1").output().unwrap();
            assert!(out.status.success(), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
            return;
        }

        let session = std::sync::Arc::new(crate::Session::default());
        let outer = parse_source(&session, b"mod a { fn f() {} }", 2021).unwrap();
        let _phase = zone::compiler_thread();
        let mut middle = parse_source(&session, b"fn g() {}", 2021).unwrap();
        middle.rule_scopes = vec![(1, 2)];
        let reused = middle.scope_stack.as_ptr();
        {
            let _job = zone::job("parser scratch", true);
            let mut inner = parse_source(&session, b"fn h() {}", 2021).unwrap();
            // Reallocation of an existing kept Vec can remain kept. Start this one in the job.
            inner.item_start = Vec::new();
            inner.item_start.resize(256, [0; 2]);
            inner.frag_groups.extend((0..5000).map(|k| (k, k)));
            inner.frags.extend((0..5000).map(|k| (k, 0)));
            inner.rule_scopes = zone::slots_with(|| vec![(3, 4)]);
            if zone::compiler_arena_enabled() {
                assert!(zone::burst_owns(inner.item_start.as_ptr().cast()));
                assert!(zone::slots_owns(inner.rule_scopes.as_ptr().cast()));
            }
            // Give the public map a foreign table with exactly its original kept capacity.
            middle.frag_groups = HashMap::with_capacity_and_hasher(INIT_MAP_CAP, Default::default());
            assert_eq!(middle.frag_groups.capacity(), middle.caps.frag_groups);
            drop(inner);
            drop(middle);
        }
        drop(outer);
        PARSER_SCRATCH.with(|stack| {
            let mut stack = stack.borrow_mut();
            assert_eq!(stack.len(), MAX_SCRATCH_DEPTH);
            assert!(!arena_owns(stack.as_ptr().cast()));
            for row in stack.iter_mut() {
                let s = row.buffers.as_mut().unwrap();
                fn vector<T>(v: &Vec<T>) {
                    assert!(v.is_empty());
                    assert!(v.capacity() == 0 || !arena_owns(v.as_ptr().cast()));
                }
                macro_rules! vectors { ($($f:ident),*) => { $(vector(&s.$f);)* }; }
                vectors!(item_start, path_buf, tok_undo, scope_stack, rule_scopes, foreign_rules,
                    extra_items, extra_assoc_items, pending_inner, lit_errs, pending_shape);
                vector(row.modules.as_ref().unwrap());
                let interp = row.interp.as_ref().unwrap();
                assert!(interp.map.is_empty());
                assert_eq!(interp.map.capacity(), interp.kept_cap);
                vector(s.cfg_select_rest.get_mut());
                vector(s.cfg_select_ends.get_mut());
                macro_rules! tables { ($($f:ident),*) => { $(
                    assert!(s.$f.is_empty() && s.$f.capacity() <= MAX_RETAIN_MAP_CAP);
                    assert_eq!(s.$f.capacity(), s.caps.$f, "{}", stringify!($f));
                )* }; }
                tables!(frag_groups, empty_vis, frags, meta_frags, synth_parens);
                assert!(!arena_owns(std::ptr::from_ref(s.frag_groups.entry(0).or_insert(0)).cast()));
                s.frag_groups.clear();
                assert!(!arena_owns(std::ptr::from_ref(s.frags.entry(0).or_insert(0)).cast()));
                s.frags.clear();
            }
        });
        let next = parse_source(&session, b"", 2021).unwrap();
        assert_eq!(next.scope_stack.as_ptr(), reused);
        drop(next);
        assert!(parse_source(&session, b"fn broken(", 2021).is_err());
        PARSER_SCRATCH.with(|stack| assert_eq!(stack.borrow().len(), MAX_SCRATCH_DEPTH));
        crate::memo_local::retire_all();
        PARSER_SCRATCH.with(|stack| assert_eq!(stack.borrow().capacity(), 0));
    }

    #[test]
    fn body_env_follows_the_node_or_the_legacy_name() {
        use std::sync::Arc;
        const NAME: &str = "lazy_env_twins";
        const KEY: &str = "RELAX_LAZY_OPTION_89C2";
        crate::crates::set_crate_env(NAME, vec![("LAZY_SHARED".into(), "legacy".into()), (KEY.into(), "registered".into())]);
        let sess = Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(&sess, &[]);
        let node = |value: &str, empty: bool| {
            let mut env = vec![("LAZY_SHARED".into(), value.into())];
            if empty { env.push((KEY.into(), String::new())); }
            let n = crate::crates::CrateNode { name: NAME, version: "1", root: "lib.rs", edition: 2021,
                registry: false, proc_macro: false, bin: false, harness: false, host: false, features: &[], cfg: &[], env: &env, deps: &[] };
            Arc::new(crate::crates::CrateEnv::new(&n, &[], &[]).unwrap())
        };
        let parse = |env| {
            let ctx = crate::builtins::FileCtx::new(NAME, "lib.rs", NAME, &cfg).with_env(env);
            let scope = crate::macros::MacroScope::new(Arc::new(crate::macros::MacroTable::default()));
            // `f` reads late inputs, which the load expands (skip_body::PURE_EXPR_BUILTINS); `g` stays lazy
            let src = br#"fn f() { (env!("LAZY_SHARED"), option_env!("RELAX_LAZY_OPTION_89C2")); } fn g() { let a = 1 + 2; }"#;
            let (f, _) = parse_owned_ctx(&sess, src.to_vec(), None, 2021, Some(scope), NAME, Some(std::rc::Rc::new(ctx)), true).unwrap();
            assert!(f.lazy.is_some() && f.part.get().is_none());
            f
        };
        let (mut a, b, legacy) = (parse(Some(node("first", true))), parse(Some(node("second", false))), parse(None));
        // A recursive demand from the loader cannot wait on itself or publish a
        // placeholder. The outer miss still needs the original node for parsing.
        let nested = cfg.clone();
        assert!(a.defer_part(move |file| {
            assert!(file.part(&nested).is_none());
            assert!(file.part.get().is_none() && file.ast.part.get().is_none());
            None
        }));
        let expand = |f: &ParsedFile| {
            // (bodies by item: `g` is item 1)
            let part = f.part(&cfg).unwrap();
            assert!(part.bodies.get(0).is_none() && part.bodies.get(1).unwrap().is_ok());
            String::from_utf8_lossy(&f.src[f.src_len as usize..]).replace(' ', "")
        };
        let (b, a, legacy) = (expand(&b), expand(&a), expand(&legacy));
        assert!(a.contains(r#""first""#) && a.contains(r#"Some("")"#), "{a}");
        assert!(b.contains(r#""second""#) && b.contains("None") && !b.contains("registered"), "{b}");
        assert!(legacy.contains(r#""legacy""#) && legacy.contains(r#"Some("registered")"#), "{legacy}");
    }

    #[test]
    fn file_lazy_presence_and_reencoding_leave_the_context_deferred() {
        use crate::crate_image::{decode, encode};
        let ctx = LazyCtx { krate: "test".into(), path: "module.rs".into(), module_path: "module".into(),
            mods: vec![(3, vec!["submodule".repeat(100)])], s2_fmt: true };
        let bytes = encode(&FileLazy::from(Some(Box::new(ctx))));
        assert_eq!(bytes[0], 2);
        assert!(decode::<FileLazy>(&bytes[..bytes.len()-1]).is_none());
        let mapped = FileLazy::mapped(Box::leak(bytes.clone().into_boxed_slice()));
        assert!(mapped.is_some());
        assert_eq!(encode(&mapped), bytes);
        assert!(mapped.value.get().is_none());
        assert_eq!(mapped.as_ref().unwrap().mods[0].1[0], "submodule".repeat(100));
        assert!(FileLazy::mapped(&[0]).is_none());
    }

    #[test]
    fn token_file_parse_errors_keep_authored_file_and_entire_span() {
        use crate::pm_tokens::{TokenStream, TokenTree, Ident, Punct, Spacing, Span};
        let sess = std::sync::Arc::new(crate::Session::default());
        let p = crate::program::Program::new(&sess);
        let path = "/fake/syntax.rs";
        let other = "/fake/other.rs";
        p.sources.register(path, std::sync::Arc::from(&b"authored syntax"[..])).unwrap();
        let id = p.sources.register(other, std::sync::Arc::from(&b"header\n  authored_type\n"[..])).unwrap();
        let span = Span { file: id, lo: 9, hi: 23, ..Span::DUMMY };
        let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("test", path, "test", &crate::cfg::CfgSet::host(&sess, &[])));
        let stream = TokenStream { trees: vec![
            TokenTree::Ident(Ident::new("struct", Span { lo: 0, hi: 15, ..Span::DUMMY })),
            TokenTree::Punct(Punct { ch: ';', spacing: Spacing::Alone, span }),
        ] };
        let (at, msg) = match parse_token_stream(stream, path, 2021, None, ctx, p.sources.clone(), false) {
            Err(e) => e, Ok(_) => panic!("expected an error"),
        };
        assert_eq!(at, span.into());
        let d = p.parse_diagnostic(path, at, msg).unwrap();
        assert_eq!((d.file.as_str(), d.line, d.col), (other, 2, 3));
        assert_eq!((d.end_line, d.end_col), (3, 1));
    }
    #[test]
    fn nested_macro_parse_error_uses_outer_call() {
        let sess = &std::sync::Arc::new(crate::Session::default());
        let source = b"macro_rules! inner { () => { fn broken() { let = ; } } }\nmacro_rules! outer { () => { inner!(); } }\nouter!();\n".to_vec();
        let call = source.windows(9).rposition(|s| s == b"outer!();").unwrap() as u32;
        let result = parse_owned_ctx(sess, source,None,2021,Some(crate::macros::MacroScope::new(std::sync::Arc::new(crate::macros::MacroTable::default()))),"test",None,false);
        match result { Err((pos,_)) => assert_eq!(pos,call), Ok(_) => panic!("expected a parse error") }
    }

    /// relax issue 111: a cfg predicate inside configured-out code is never evaluated, so its
    /// shape is not checked either (rustc only needs the stripped code to parse).
    #[test]
    fn malformed_mapped_lazy_flags_have_no_decoded_rows() {
        let flags = LazyFlags::Mapped(&[11, 0, 17, u32::MAX]);
        assert_eq!(flags.get(1), None);
        assert_eq!(flags.iter().next(), None);
        assert_eq!(LazyFlags::Mapped(&[11]).iter().len(), 0);
    }

    #[test]
    fn cfg_predicates_inside_configured_out_code_are_not_checked() {
        let sess = &std::sync::Arc::new(crate::Session::default());
        let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("test", "/fake/cfg_out.rs", "test", &crate::cfg::CfgSet::host(sess, &[])));
        let parse = |src: &str| {
            let scope = crate::macros::MacroScope::new(std::sync::Arc::new(crate::macros::MacroTable::default()));
            parse_owned_ctx(sess, src.as_bytes().to_vec(), None, 2021, Some(scope), "test", Some(ctx.clone()), false).map(|_| ()).map_err(|(_, msg)| msg)
        };
        let stripped = "fn main() {\n    #[cfg(any())]\n    {\n        #[cfg(version(\"1.76\"))]\n        let unused = 1;\n    }\n}\n#[cfg(any())]\nfn gone() { #[cfg(version(\"1.76\"))] let unused = 1; }\n";
        assert_eq!(parse(stripped), Ok(()), "a predicate in stripped code");
        let live = "fn main() {\n    #[cfg(all())]\n    {\n        #[cfg(version(\"1.76\"))]\n        let unused = 1;\n    }\n}\n";
        let msg = parse(live).expect_err("a predicate in configured-in code is still checked");
        assert!(msg.contains("invalid predicate"), "{msg}");
    }

    #[test]
    fn a_removed_statement_call_makes_no_macro_lookup() {
        let sess = &std::sync::Arc::new(crate::Session::default());
        let failed = |src: &[u8]| {
            let scope = crate::macros::MacroScope::new(std::sync::Arc::new(crate::macros::MacroTable::default()));
            let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("test", "/fake/removed_call.rs", "test", &crate::cfg::CfgSet::host(sess, &[])));
            let (_, used) = parse_owned_ctx(sess, src.to_vec(), None, 2021, Some(scope), "test", Some(ctx), false).map_err(|(_, m)| m).unwrap();
            used.unwrap().failed_lookups(|_| false)
        };
        for removed in [
            "#[cfg(any())] dep::check!(1);",
            "#[cfg(any())] check! { 1 }",
            "#[cfg(any())] check!(1); let _a = 1;",
            r#"#[cfg(any())] println!("a "b" c");"#,
            r#"#[cfg(any())] #[doc = "a"b] check!(1);"#,
        ] {
            let found = failed(format!("const _: () = {{ {removed} }};").as_bytes());
            assert!(found.is_empty(), "{removed}: {found:?}");
        }
        assert_eq!(failed(b"const _: () = { #[cfg(all())] check!(1); };").len(), 1);
    }

    /// relax issue 112: an attribute's value in configured-out code is not expanded (no macro
    /// resolves there): a built-in around a macro call stopped the load with "expected a literal".
    #[test]
    fn attribute_values_inside_configured_out_code_are_not_expanded() {
        let sess = &std::sync::Arc::new(crate::Session::default());
        let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("test", "/fake/cfg_out_value.rs", "test", &crate::cfg::CfgSet::host(sess, &[])));
        let scope = crate::macros::MacroScope::new(std::sync::Arc::new(crate::macros::MacroTable::default()));
        let src = "macro_rules! name { () => { \".data.relax\" } }\n#[cfg(any())]\nmod gone {\n    #[link_section = concat!(name!())]\n    static S: u32 = 0;\n}\n#[link_section = concat!(name!())]\nstatic LIVE: u32 = 0;\n";
        let r = parse_owned_ctx(sess, src.as_bytes().to_vec(), None, 2021, Some(scope), "test", Some(ctx), false).map(|_| ()).map_err(|(_, msg)| msg);
        assert_eq!(r, Ok(()), "a value macro in a configured-out module");
    }

    #[test]
    fn unsafe_linkage_attr_macros_expand_and_preserve_unsafe_wrapper() {
        let sess = &std::sync::Arc::new(crate::Session::default());
        let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("test", "/fake/unsafe_linkage.rs", "test", &crate::cfg::CfgSet::host(sess, &[])));
        let scope = crate::macros::MacroScope::new(std::sync::Arc::new(crate::macros::MacroTable::default()));
        let src = concat!(
            "#[unsafe(link_section = concat!(\".zz\", \"$m\"))]\n",
            "static S: u32 = 1;\n",
            "#[unsafe(export_name = concat!(\"exp_\", \"fn\"))]\n",
            "pub extern \"C\" fn f() {}\n",
            "extern \"C\" {\n",
            "    #[unsafe(link_name = concat!(\"__start_\", \"zz\"))]\n",
            "    static START: u32;\n",
            "}\n",
        );
        let (file, _) = parse_owned_ctx(sess, src.as_bytes().to_vec(), None, 2021, Some(scope), "test", Some(ctx), false)
            .map_err(|(_, msg)| msg)
            .expect("unsafe linkage attributes with concat! parse cleanly");
        let collect = |item: &crate::ast::Item| -> Vec<String> {
            file.ast.list(item.attrs).iter().map(|a| {
                let meta = a.meta_tokens(|i| file.tok(i).kind);
                assert_ne!(meta, a.toks, "unsafe(...) wrapper should be preserved");
                (meta.lo..meta.hi).map(|i| file.tok_text(i)).collect::<Vec<_>>().join(" ")
            }).collect()
        };
        let rendered: Vec<String> = file.ast.items.iter().flat_map(collect).collect();
        assert!(rendered.iter().any(|s| s == "link_section = \".zz$m\""), "{rendered:?}");
        assert!(rendered.iter().any(|s| s == "export_name = \"exp_fn\""), "{rendered:?}");
        assert!(rendered.iter().any(|s| s == "link_name = \"__start_zz\""), "{rendered:?}");
    }

    /// `diagnostic_positions` answers as `diagnostic_pos` for every token of a file with nested
    /// expansions and substituted fragments, the positions asked in the file's order, backwards
    /// and out of order.
    #[test]
    fn rising_diagnostic_positions_are_diagnostic_pos() {
        let sess = &std::sync::Arc::new(crate::Session::default());
        let scope = crate::macros::MacroScope::new(std::sync::Arc::new(crate::macros::MacroTable::default()));
        let mut src = String::from("macro_rules! leaf { ($n:ident, $e:expr) => { fn $n() -> u32 { 1 + $e } } }\n\
            macro_rules! pair { ($a:ident, $b:ident) => { leaf!($a, 1); leaf!($b, { let x = 2; x }); } }\n");
        for i in 0..60 { src.push_str(&format!("pair!(a{i}, b{i});\nfn plain{i}() -> u32 {{ a{i}() }}\n")); }
        let (file, _) = parse_owned_ctx(sess, src.into_bytes(), None, 2021, Some(scope), "test", None, false).map_err(|(_, m)| m).expect("parses");
        let positions: Vec<u32> = file.toks.iter().filter(|t| t.kind != T::Eof).map(|t| t.lo).collect();
        assert!(positions.iter().filter(|&&p| p >= file.src_len && file.diagnostic_pos(p) < file.src_len).count() > 1000, "the file has expansions");
        let n = positions.len();
        let orders: [Vec<usize>; 3] = [(0..n).collect(), (0..n).rev().collect(), (0..n).map(|i| i * 7919 % n).collect()];
        for order in orders {
            let mut rising = file.diagnostic_positions();
            for i in order {
                assert_eq!(rising.at(positions[i]), file.diagnostic_pos(positions[i]), "token {i} at {}", positions[i]);
            }
        }
    }

    fn parse_error_with_macros(source: &str) -> (usize, usize, String) {
        let sess = &std::sync::Arc::new(crate::Session::default());
        let scope = crate::macros::MacroScope::new(std::sync::Arc::new(crate::macros::MacroTable::default()));
        match parse_owned_ctx(sess, source.as_bytes().to_vec(), None, 2021, Some(scope), "test", None, false) {
            Err((pos, msg)) => {
                let (l, c) = crate::source::line_col(source.as_bytes(), &crate::source::line_starts(source.as_bytes()), pos);
                (l, c, msg)
            }
            Ok(_) => panic!("expected a parse error"),
        }
    }

    /// A lost brace, an expansion earlier in the file: the file's end is at the position of the
    /// first expansion's text, and the error went to that expansion's call.
    #[test]
    fn a_lost_brace_is_reported_where_it_is_not_at_the_files_first_expansion() {
        let (l, c, msg) = parse_error_with_macros("macro_rules! m { () => { struct A; } }\nm!();\nmod tests {\n    fn lost() {\n        if a {\n    }\n}\n");
        assert_eq!((l, c), (5, 14), "{msg}");
        assert!(msg.starts_with("this file contains an unclosed delimiter"), "{msg}");
    }

    /// The same for a file that pairs up and ends too soon.
    #[test]
    fn an_error_at_the_files_end_is_reported_there_not_at_the_files_first_expansion() {
        let (l, _, msg) = parse_error_with_macros("macro_rules! m { () => { struct A; } }\nm!();\nstruct B\n");
        assert_eq!(l, 4, "{msg}");
    }

    /// The first expansion's own first token keeps going to its call.
    #[test]
    fn an_error_at_the_first_expansions_first_token_stays_at_its_call() {
        let (l, _, msg) = parse_error_with_macros("macro_rules! m { () => { = } }\nstruct A;\nm!();\n");
        assert_eq!(l, 3, "{msg}");
    }

    /// Parse and match errors about a `macro_rules!` of the file are where rustc reports them (its
    /// emitter keeps a local macro's spans): a token the body wrote at its place in the
    /// definition, a substituted fragment at its `$x`, a failed match at the input token no arm
    /// took, an unexpected end just after the input's last token. (The macros above have no file: another
    /// file's, at the call.) A lazily parsed body in an expansion reports its error the same way,
    /// not at the file's last byte.
    #[test]
    fn macro_parse_errors_are_where_rustc_reports_them() {
        let sess = &std::sync::Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("test", "/fake/macro_errors.rs", "test", &cfg));
        let parse = |src: &str, lazy: bool| {
            let scope = crate::macros::MacroScope::new(std::sync::Arc::new(crate::macros::MacroTable::default()));
            parse_owned_ctx(sess, src.as_bytes().to_vec(), None, 2021, Some(scope), "test", Some(ctx.clone()), lazy)
        };
        // (each with rustc's line and column)
        for (src, want) in [
            // a token the body wrote, and the first expansion's first token
            ("macro_rules! m { () => { fn f() { let x = ; } } }\nm!();\n", (1, 43)),
            ("macro_rules! m { () => { = } }\nstruct A;\nm!();\n", (1, 26)),
            ("macro_rules! m { ($i:ident) => { fn f() { let $i = ; } } }\nm!(x);\n", (1, 52)),
            // a fragment where its kind cannot go: its `$x`
            ("macro_rules! m { ($t:ty) => { fn f() { let v = $t; } } }\nm!(u32);\n", (1, 48)),
            ("macro_rules! as_item { ($s:stmt) => { $s }; }\nas_item!(const VALUE: u32 = 7;);\n", (1, 39)),
            // the input token no arm took; the end of the input: just after its last token, an
            // empty input at the call
            ("macro_rules! m { ($a:literal) => {} }\nfn f() { m!(1 2); }\n", (2, 15)),
            ("macro_rules! m { ($a:expr, $b:expr) => {} }\nfn f() { m!(1,  ); }\n", (2, 15)),
            ("macro_rules! m { ($a:expr, $b:expr) => {} }\nfn f() { m!(  ); }\n", (2, 10)),
            // a fragment forwarded through two macros, refused by the innermost: the last `$e`
            ("macro_rules! inner { ($i:ident) => { 0 } }\nmacro_rules! mid { ($e:expr) => { inner!($e) } }\nmacro_rules! outer { ($e:expr) => { mid!($e) } }\nfn f() -> i32 { outer!(x) }\n", (2, 42)),
        ] {
            let (pos, msg) = match parse(src, false) { Err(e) => e, Ok(_) => panic!("expected a parse error: {src}") };
            let (l, c) = crate::source::line_col(src.as_bytes(), &crate::source::line_starts(src.as_bytes()), pos);
            assert_eq!((l, c), want, "{msg}: {src}");
        }
        let src = "macro_rules! m { () => { fn f() { let x = ; } } }\nm!();\n";
        let (pf, _) = parse(src, true).unwrap_or_else(|(_, msg)| panic!("the load skips the body: {msg}"));
        let body = (0..pf.ast.items.len() as u32).find_map(|i| pf.lazy_body(ItemId(i), &cfg)).expect("a lazily parsed body");
        let err = body.expect_err("the body does not parse");
        assert!(err.starts_with("/fake/macro_errors.rs:1:43: "), "{err}");
    }

    #[test]
    fn a_load_that_records_lints_numbers_a_file_as_a_run_does() {
        // std's io/error/repr_bitpacked.rs kind_from_prim: a block ending in a call of a body-local
        // macro whose expansion holds an item. A load that records lints (`makepad check` / `test`)
        // first looks at the expansion's shape (the trailing-semicolon lint). What that look parsed
        // stayed in the tree: the file numbered differently from a run's (707 exprs against 356),
        // its cached code was another program's numbering, and the expansion's item was there twice.
        // (In a test build the look itself checks the whole parser before and after: look_ahead.)
        let src = b"fn kind(k: u32) -> Option<u32> {\n    let k = k + 0;\n    macro_rules! pick {\n        ($($v:literal),*) => {{\n            const _: fn(u32) = |x| match x { $($v => (),)* _ => () };\n            match k { $(n if n == $v => Some($v),)* _ => None }\n        }};\n    }\n    pick!(1, 2, 3)\n}\n";
        let sess = &std::sync::Arc::new(crate::Session::default());
        let parse = || match parse_owned_ctx(sess, src.to_vec(), None, 2021, Some(crate::macros::MacroScope::new(std::sync::Arc::new(crate::macros::MacroTable::default()))), "test", None, false) {
            Ok((pf, _)) => pf,
            Err((at, m)) => panic!("parse error at {at}: {m}"),
        };
        crate::macros::uses::record(true);
        let linted = parse();
        crate::macros::uses::record(false);
        let run = parse();
        let consts = |pf: &ParsedFile| pf.ast.items.iter().filter(|it| matches!(it.kind, ItemKind::Const(..))).count();
        assert_eq!((consts(&linted), consts(&run)), (1, 1), "the expansion's const item, once");
        assert_eq!(linted.ast.ends(), run.ast.ends());
        assert_eq!(linted.numbering(), run.numbering());
    }

    #[test]
    #[should_panic(expected = "Parser::look_ahead left a trace")]
    fn a_look_ahead_that_leaves_any_field_changed_fails() {
        // the whole-parser check a test build makes around every look: a field look_ahead does not
        // take back (a parse without expansion adds no fragment) changed inside it
        let sess = &std::sync::Arc::new(crate::Session::default());
        let src = b"fn f() {}\n".to_vec();
        let mut toks = Vec::new();
        assert!(crate::lexer::lex(&src, 2021, &mut toks).is_ok());
        let mut p = Parser::new(sess, &src, toks, 2021);
        p.look_ahead(|p| { p.frags.insert(7, TY_START); });
    }
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&LAZY_STATS, [const { std::sync::atomic::AtomicU64::new(0) }; 18]);
    reset(&LAZY_MACROS, relax_session::sync::Mutex::new(std::collections::BTreeMap::new()));
    reset(&LAZY_WHY_PARSED, relax_session::sync::Mutex::new(std::collections::BTreeMap::new()));
    reset(&LAZY_AUTO, std::sync::atomic::AtomicBool::new(false));
    reset(&LAZY_PARSED, [const { std::sync::atomic::AtomicU64::new(0) }; 2]);
    reset(&SKELETON_VERIFY, std::sync::OnceLock::new());
}

/// The built-in macros whose arguments the parser reads in place (MacArgs): a call of another name
/// that no macro resolved keeps no arguments, and is no macro of its scope.
pub fn args_in_place(name: &[u8]) -> bool {
    matches!(
        name,
        b"format" | b"print" | b"println" | b"eprint" | b"eprintln" | b"write" | b"writeln" | b"panic" | b"format_args"
            | b"vec" | b"assert" | b"assert_eq" | b"assert_ne" | b"debug_assert" | b"debug_assert_eq" | b"debug_assert_ne"
            | b"matches" | b"assert_matches" | b"debug_assert_matches" | b"unreachable" | b"todo" | b"unimplemented" | b"dbg" | b"asm"
            | b"global_asm" | b"naked_asm"
    )
}

#[cfg(test)]
mod skeleton_tests {
    use super::*;

    type Parsed = Result<ParsedFile, (u32, String)>;

    /// `src` parsed lazily twice, in a macro scope and file context: from its skeleton lex
    /// (`lexer::lex_skeleton_soa`) and from its full lex
    fn parse_both(sess: &std::sync::Arc<crate::Session>, cfg: &crate::cfg::CfgSet, src: &[u8]) -> (Parsed, Parsed) {
        let parse = |pre: Option<crate::lexer::LexToks>| {
            let scope = crate::macros::MacroScope::new(std::sync::Arc::new(crate::macros::MacroTable::default()));
            let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("test", "skeleton.rs", "test", cfg));
            parse_owned_ctx(sess, src.to_vec(), pre, 2021, Some(scope), "test", Some(ctx), true).map(|r| r.0)
        };
        let skeleton = crate::lexer::lex_skeleton_soa(src, 2021).unwrap();
        assert!(skeleton.kinds.contains(&T::LazyBody), "the skeleton lex keeps a lazy body: {}", String::from_utf8_lossy(src));
        (parse(Some(skeleton)), parse(None))
    }

    fn deferred(pf: &ParsedFile) -> Vec<bool> {
        pf.ast.items.iter().filter_map(|it| match &it.kind {
            ItemKind::Fn(sig, body, _) => Some(body.is_none() && pf.ast.fn_sig(*sig).lazy_body.is_some()),
            _ => None,
        }).collect()
    }

    /// A file that can shadow a pure built-in macro (a local `macro_rules! vec`, `#[no_implicit_prelude]`)
    /// parses from its full lex though the skeleton lex was offered, exactly as the full lex parses;
    /// a file that cannot keeps its skeleton, and the bodies it defers parse as the full lex's do.
    /// Each pure built-in passes body_outline's own test of a body it may skip.
    #[test]
    fn skeleton_lexer_shadowed_builtin_macro_falls_back_eager() {
        let sess = &std::sync::Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        let shadowed: [&[u8]; 3] = [
            b"macro_rules! vec { ($($t:tt)*) => { 0 } }\nfn f() -> u32 { let v = vec![1]; v }\nfn g() { let a = 1 + 2; }",
            b"#![no_implicit_prelude]\nfn f() { let v = ::std::vec![1]; }\nfn g() { let a = 1 + 2; }",
            b"fn g() { let a = 1 + 2; }\nmacro_rules! r#format { () => {} }\nfn f() { format!(); }",
        ];
        for src in shadowed {
            let (skel, full) = parse_both(sess, &cfg, src);
            let (skel, full) = (skel.unwrap(), full.unwrap());
            let text = String::from_utf8_lossy(src);
            assert!(!skel.skeleton_lex && skel.lazy_flags.is_empty(), "shadowed file kept its skeleton: {text}");
            assert!(skel.toks.same_tokens(&full.toks), "tokens: {text}");
            assert_eq!(skel.authored_n, full.authored_n, "authored tokens: {text}");
            assert_eq!(deferred(&skel), deferred(&full), "deferred bodies: {text}");
            assert_eq!(skel.ast.items.len(), full.ast.items.len(), "items: {text}");
            verify_lazy_parse("shadowed.rs", &skel, &full, &cfg);
        }
        // every pure built-in: deferred by the full lex's body_outline, a lazy body of the skeleton
        let args = |name: &str| match name {
            "write" | "writeln" => "(w, \"{}\", 1)",
            "vec" => "[1, 2]",
            "assert" | "debug_assert" => "(true)",
            "assert_eq" | "assert_ne" | "debug_assert_eq" | "debug_assert_ne" | "matches" => "(1, 1)",
            "concat" => "(\"a\", 1)",
            "stringify" => "(a b)",
            "line" | "column" | "file" | "module_path" | "panic" | "todo" | "unimplemented" | "unreachable" => "()",
            "cfg" => "(test)",
            "dbg" => "(1)",
            _ => "(\"{}\", 1)",
        };
        for name in crate::skip_body::PURE_EXPR_BUILTINS {
            let src = format!("fn f(w: &mut String) {{ let _ = {name}!{}; }}\n", args(name));
            let (skel, full) = parse_both(sess, &cfg, src.as_bytes());
            let (skel, full) = (skel.unwrap(), full.unwrap());
            assert_eq!(deferred(&full), [true], "body_outline keeps a `{name}!` body eager");
            assert!(skel.skeleton_lex && skel.lazy_flags.len() == 1, "`{name}!`: {:?}", skel.lazy_flags);
            assert_eq!(deferred(&skel), [true], "`{name}!` skeleton");
            verify_lazy_parse("pure.rs", &skel, &full, &cfg);
        }
        // `env!` / `option_env!` read late inputs: both lexes parse their bodies at load
        for call in ["env!(\"PATH\")", "option_env!(\"RELAX_SKELETON_TEST\")"] {
            let src = format!("fn f() {{ let _ = {call}; }}\nfn g() {{ let a = 1 + 2; }}\n");
            let (skel, full) = parse_both(sess, &cfg, src.as_bytes());
            let (skel, full) = (skel.unwrap(), full.unwrap());
            assert_eq!(deferred(&full), [false, true], "body_outline defers a `{call}` body");
            assert_eq!(deferred(&skel), [false, true], "`{call}` skeleton");
        }
    }

    /// A body that defines a macro parses at load, and its rules' text is no call: a lookup that
    /// finds no definition sends the loader to the outline of the whole crate graph.
    #[test]
    fn a_body_with_a_macro_of_its_own_parses_at_load_and_looks_up_no_rule_text() {
        let sess = &std::sync::Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        for body in ["macro_rules! m { ($a:expr $(, $r:ident!())?) => { $a } } m!(1)", "macro_rules! vec { ($a:expr) => { $a } } vec![1]"] {
            let src = format!("fn f() -> u32 {{ {body} }}\nfn g() {{ let a = 1 + 2; }}\n");
            let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("own", "own.rs", "own", &cfg));
            let scope = crate::macros::MacroScope::new(std::sync::Arc::new(crate::macros::MacroTable::default()));
            let (full, used) = parse_owned_ctx(sess, src.into_bytes(), None, 2021, Some(scope), "own", Some(ctx), true).unwrap();
            assert_eq!(deferred(&full), [false, true], "{body}");
            assert!(used.unwrap().failed_lookups(|_| false).is_empty(), "{body}");
        }
    }

    /// A `fn(..)` type in a body names no item: both lexes defer the body and parse it alike later.
    /// A nested fn is an item, and an `extern` fn type may be one's start: those parse at load.
    #[test]
    fn a_fn_pointer_type_defers_its_body_and_a_nested_fn_does_not() {
        let sess = &std::sync::Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        for body in ["let g: fn(u32) -> u32 = h; g(1)", "h as fn (u32) -> u32 as usize as u32",
            "let g: for<'a> fn(&'a u32, fn()) -> &'a u32 = k; *g(&1, || {})", "let g: Option<unsafe fn()> = None; size_of::<[fn(); 2]>() as u32"] {
            let src = format!("fn f() -> u32 {{ {body} }}\n");
            let (skel, full) = parse_both(sess, &cfg, src.as_bytes());
            let (skel, full) = (skel.unwrap(), full.unwrap());
            assert_eq!((deferred(&skel), deferred(&full)), (vec![true], vec![true]), "{body}");
            verify_lazy_parse("fn_type.rs", &skel, &full, &cfg);
            // the deferred body is the one the parse at load makes
            let mut lex = crate::lexer::LexToks::default();
            crate::lexer::lex_soa(src.as_bytes(), 2021, &mut lex).unwrap();
            let eager = parse_owned_ctx(sess, src.clone().into_bytes(), Some(lex), 2021, None, "test", None, false).unwrap().0;
            let (part, ast) = parse_part(&full, &cfg);
            let (block, _) = part.bodies.get(0).unwrap().unwrap();
            let ItemKind::Fn(_, at_load, _) = &eager.ast.items[0].kind else { panic!("{body}") };
            let at_load = at_load.get().expect("no lazy bodies asked for");
            assert_eq!((ast.block(block).lo, ast.block(block).hi), (eager.ast.block(at_load).lo, eager.ast.block(at_load).hi), "{body}");
        }
        for body in ["fn inner(g: fn(u32)) {} let g: fn(u32) = inner; g(1)", "fn inner() {} inner()", "let g: extern \"C\" fn(u32) = h; g(1)",
            "extern \"C\" fn inner() {} inner()", "let g: fn() -> [u8; { const N: usize = 2; N }] = h;", "let g: fn(u32) = h; struct S; g(1)",
            "struct S; impl S { fn inner(&self) {} } S.inner()", "macro_rules! m { () => { 1 } } let _ = m!();", "#[no_mangle] pub extern \"C\" fn inner() {}",
            "#[export_name = \"x\"] fn inner() {}", "extern \"C\" { fn inner(); }", "use std::mem; mem::drop(1)", "mod m { pub struct S; }", "static S: u8 = 0; let _ = S;"] {
            let src = format!("fn f() {{ {body} }}\nfn plain() {{ let a = 1; }}\n");
            let (skel, full) = parse_both(sess, &cfg, src.as_bytes());
            let (skel, full) = (skel.unwrap(), full.unwrap());
            for pf in [&skel, &full] {
                // (its nested items come first)
                let names = pf.ast.items.iter().filter(|it| matches!(it.kind, ItemKind::Fn(..))).map(|it| &src[it.name.lo as usize..it.name.hi as usize]);
                let deferred: Vec<_> = names.zip(deferred(pf)).filter(|x| x.0 != "inner").collect();
                assert_eq!(deferred, [("f", false), ("plain", true)], "{body}");
            }
            verify_lazy_parse("nested_item.rs", &skel, &full, &cfg);
        }
    }

    /// A cfg-false fn's lazy body is checked lexically as the full lex checks it (a bad escape and
    /// a bare CR in a string fail the file at load, a clean body passes); in an active fn the same
    /// errors keep the skeleton's body deferred and fail when it is parsed, at the full lex's position.
    #[test]
    fn skeleton_lexer_cfg_false_bad_escape_and_bare_cr_parity() {
        let sess = &std::sync::Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        let at = |src: &[u8], needle: &[u8]| src.windows(needle.len()).position(|w| w == needle).unwrap() as u32;
        let failing: [(&[u8], &[u8]); 2] = [
            (b"fn ok() { let a = 1; }\n#[cfg(any())]\nfn f() { let s = \"\\q\"; }\n", b"\\q"),
            (b"fn ok() { let a = 1; }\n#[cfg(any())]\nfn f() { let s = \"a\rb\"; }\n", b"\r"),
        ];
        for (src, needle) in failing {
            let text = String::from_utf8_lossy(src);
            let (skel, full) = parse_both(sess, &cfg, src);
            let (Err(skel), Err(full)) = (skel, full) else { panic!("a lex accepted {text:?}") };
            assert_eq!(skel, full, "cfg-false body error: {text:?}");
            assert!(full.0 >= at(src, needle) - 8 && full.0 <= at(src, needle) + 2, "error position {full:?} in {text:?}");
        }
        // a clean cfg-false body: both parse, its fn keeps no body
        let clean = b"fn ok() { let a = 1; }\n#[cfg(any())]\nfn f() { let s = \"a\\n\"; nothing::here(); }\n";
        let (skel, full) = parse_both(sess, &cfg, clean);
        let (skel, full) = (skel.unwrap(), full.unwrap());
        assert!(skel.skeleton_lex);
        assert_eq!(skel.ast.items.len(), full.ast.items.len());
        verify_lazy_parse("clean.rs", &skel, &full, &cfg);
        // an active body with a bad escape: the full lex fails the file; the skeleton defers the
        // body, whose parse reports the full lex's error
        let active = b"fn ok() { let a = 1; }\nfn f() { let s = \"\\q\"; }\n";
        let (skel, full) = parse_both(sess, &cfg, active);
        let (Ok(skel), Err((pos, msg))) = (skel, full) else { panic!("active bad escape") };
        assert_eq!(deferred(&skel), [true, true]);
        let item = ItemId(skel.ast.items.len() as u32 - 1);
        let err = skel.lazy_body(item, &cfg).expect("deferred body").unwrap_err();
        assert!(err.contains(&msg), "body error {err:?}, file error {msg:?} at {pos}");
        // a bare CR outside literals is whitespace to both lexes; the skeleton lex keeps that
        // body's tokens (the parse may still defer it the ordinary way, as the full lex's does)
        let cr = b"fn ok() { let a = 1; }\nfn f() { let a = 1;\r let b = 2; }\n";
        let (skel, full) = parse_both(sess, &cfg, cr);
        let (skel, full) = (skel.unwrap(), full.unwrap());
        assert!(skel.skeleton_lex && skel.lazy_flags.len() == 1, "bare CR body is no lazy body: {:?}", skel.lazy_flags);
        assert_eq!(deferred(&skel), deferred(&full));
        verify_lazy_parse("cr.rs", &skel, &full, &cfg);
    }

    /// A cfg-stripped fn's lazy body is lexed, validated and parsed as the full lex's
    /// parse_stripped does: a quote-less lexical error (`0b2`, `0x`, `1e`, a stray `` ` `` or `\`)
    /// and a syntax error fail the file alike, at the same place; a clean stripped body passes.
    #[test]
    fn skeleton_cfg_false_body_lexes_and_parses_like_full_lex() {
        let sess = &std::sync::Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        for body in ["let x = 0b2;", "let x = 0x;", "let x = 1e;", "let x = `;", "let x = \\;", "let = ;", "let x = (1;]"] {
            let src = format!("fn ok() {{ let a = 1; }}\n#[cfg(any())]\nfn f() {{ {body} }}\n");
            let skeleton = crate::lexer::lex_skeleton_soa(src.as_bytes(), 2021);
            let Ok(skeleton) = skeleton else { continue };
            if skeleton.lazy_meta.len() != 2 { continue; }
            let (skel, full) = parse_both(sess, &cfg, src.as_bytes());
            assert!(full.is_err(), "the full lex accepts {src:?}");
            assert_eq!(skel.err(), full.err(), "stripped body {body:?}");
        }
        // the two at the heart of it are lazy bodies of the skeleton lex
        for body in ["let x = 0b2;", "let = ;"] {
            let src = format!("fn ok() {{ let a = 1; }}\n#[cfg(any())]\nfn f() {{ {body} }}\n");
            assert_eq!(crate::lexer::lex_skeleton_soa(src.as_bytes(), 2021).unwrap().lazy_meta.len(), 2, "{src:?}");
        }
        let clean = b"fn ok() { let a = 1; }\n#[cfg(any())]\nfn f() { let x = 0b1; let v = vec![x]; nothing::here(v); }\n";
        let (skel, full) = parse_both(sess, &cfg, clean);
        let (skel, full) = (skel.unwrap(), full.unwrap());
        assert!(skel.skeleton_lex && skel.lazy_flags.len() == 2);
        verify_lazy_parse("clean.rs", &skel, &full, &cfg);
    }

    /// RELAX_SKELETON_VERIFY's comparison: an active body with a bad escape or a U+FEFF fails
    /// the full lex's parse and only the skeleton's deferred body, with the same error (no
    /// panic); an error no deferred body has is a mismatch.
    #[test]
    fn skeleton_verify_accepts_a_deferred_body_error() {
        let sess = &std::sync::Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        for src in ["fn ok() { let a = 1; }\nfn f() { let s = \"\\q\"; }\n", "fn ok() { let a = 1; }\nfn f() {\u{FEFF}1}\n"] {
            let (skel, full) = parse_both(sess, &cfg, src.as_bytes());
            let (Ok(skel), Err((pos, msg))) = (skel, full) else { panic!("{src:?}: the skeleton defers, the full lex fails") };
            assert_eq!(deferred(&skel), [true, true], "{src:?}");
            let span = SourceSpan { file: 0, lo: pos, hi: pos };
            verify_skeleton_against_full("skeleton.rs", &skel, Err((span, msg.clone())), &cfg);
            let other = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                verify_skeleton_against_full("skeleton.rs", &skel, Err((SourceSpan { file: 0, lo: 0, hi: 0 }, "another error".into())), &cfg)
            }));
            assert!(other.is_err(), "{src:?}: an error no deferred body has passed");
        }
    }

    /// A file whose bodies call no macro records the same macro lookups from its skeleton lex as
    /// from its full lex: the pure built-ins are asked about only for a body that calls a macro.
    #[test]
    fn skeleton_parse_records_no_spurious_macro_lookups() {
        let sess = &std::sync::Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        let src = b"fn a() -> u32 { let x = 1; x + 2 }\nfn b(y: u32) -> u32 { if y > 1 { y } else { 0 } }\n";
        let parse = |pre: Option<crate::lexer::LexToks>| {
            let scope = crate::macros::MacroScope::new(std::sync::Arc::new(crate::macros::MacroTable::default()));
            let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("test", "skeleton.rs", "test", &cfg));
            parse_owned_ctx(sess, src.to_vec(), pre, 2021, Some(scope), "test", Some(ctx), true).unwrap()
        };
        let (skel, skel_used) = parse(Some(crate::lexer::lex_skeleton_soa(src, 2021).unwrap()));
        let (_, full_used) = parse(None);
        assert!(skel.skeleton_lex);
        let count = |u: &Option<crate::macros::MacroUse>| u.as_ref().map_or(0, |u| u.looked_count());
        assert_eq!(count(&skel_used), count(&full_used), "lookups recorded by the skeleton parse");
    }

    /// The lazy bodies' flags come with the tokens: a direct lazy parse (no tokens given) lexes a
    /// skeleton with them, a parse given rows and their flags (the preload's jobs) uses those flags
    /// and scans no body again, and rows without flags are scanned once.
    #[test]
    fn skeleton_lazy_meta_is_threaded_not_rescanned() {
        let sess = &std::sync::Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        let src = b"fn a() { let v = vec![1]; }\nfn b() { let x = 1; }\n";
        let ctx = || std::rc::Rc::new(crate::builtins::FileCtx::new("test", "skeleton.rs", "test", &cfg));
        let scope = || Some(crate::macros::MacroScope::new(std::sync::Arc::new(crate::macros::MacroTable::default())));
        let lexed = crate::lexer::lex_skeleton_soa(src, 2021).unwrap();
        let flags: Box<[(u32, u16)]> = lexed.lazy_meta.iter().map(|m| (m.tok_idx, m.flags)).collect();
        assert_eq!(flags.len(), 2);
        // a direct lazy parse: the skeleton lex and its flags
        let (direct, _) = parse_owned_input(sess, src.to_vec(), None, 2021, scope(), "test", Some(ctx()), true, None, None).unwrap();
        assert!(direct.skeleton_lex, "a direct lazy parse lexes a skeleton");
        assert!(direct.lazy_flags.iter().eq(flags.iter().copied()));
        assert_eq!(deferred(&direct), [true, true]);
        // not lazy, or through parse_owned_ctx: the full lex
        let (eager, _) = parse_owned_input(sess, src.to_vec(), None, 2021, scope(), "test", Some(ctx()), false, None, None).unwrap();
        assert!(!eager.skeleton_lex);
        // rows with flags marked by the test (SB_HAS_POS_MACRO, which no body here has): the
        // parse keeps the flags it was given, so it scanned no body again
        let rows = lexed.to_aos();
        let marked: Vec<crate::lexer::LazyBodyTok> = lexed.lazy_meta.iter().map(|m| crate::lexer::LazyBodyTok { tok_idx: m.tok_idx, flags: m.flags | crate::skip_body::SB_HAS_POS_MACRO }).collect();
        let pre = crate::lexer::LexToks::from_aos_with_meta(&rows, marked.clone());
        let (threaded, _) = parse_owned_input(sess, src.to_vec(), Some(pre), 2021, scope(), "test", Some(ctx()), true, None, None).unwrap();
        assert_eq!(threaded.lazy_flags.iter().map(|f| f.1).collect::<Vec<_>>(), marked.iter().map(|m| m.flags).collect::<Vec<_>>());
        // rows without flags: each body scanned once, the same flags as the lex's
        let (scanned, _) = parse_owned_input(sess, src.to_vec(), Some(crate::lexer::LexToks::from_aos(&rows)), 2021, scope(), "test", Some(ctx()), true, None, None).unwrap();
        assert!(scanned.lazy_flags.iter().eq(flags.iter().copied()));
    }

    #[test]
    fn rules_reuse_preserves_desugared_macro_docs() {
        let sess = std::sync::Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(&sess, &[]);
        let source = br#"macro_rules! items { ($($t:tt)*) => { $($t)* } }
            items! {
                /// A documented item.
                pub struct Example;
            }"#;
        let parse = |prior| {
            let reuse = crate::parse_work::Session::new(prior);
            let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("demo", "lib.rs", "demo", &cfg));
            let scope = crate::macros::MacroScope::new(std::sync::Arc::new(crate::macros::MacroTable::default()));
            let (file, _) = parse_owned_ctx(&sess, source.to_vec(), None, 2021, Some(scope), "demo", Some(ctx), true).unwrap();
            (file, reuse.finish())
        };
        let (cold, cache) = parse(std::sync::Arc::default());
        let (warm, _) = parse(cache);
        assert_eq!(cold.exp_map.len(), 2);
        assert_eq!(warm.exp_map.bytes(), cold.exp_map.bytes());
        assert_eq!(&warm.src[..], &cold.src[..]);
        assert_eq!(warm.tok_origin.bytes(), cold.tok_origin.bytes());
    }
}
