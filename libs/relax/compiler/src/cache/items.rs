
use crate::ast::{ItemId, ItemKind};
use crate::lexer::T;
use crate::parser::ParsedFile;
use crate::sip::Sip128;
use crate::reload::hash_tokens;
use crate::check_reuse::{sysroot_crate, CrateFacts, CratePlaces, TrackedConstFn};
use std::sync::{Arc, atomic::{AtomicBool, AtomicUsize, Ordering}};

/// A file's interface hash and the fn bodies outside it.
pub(crate) struct FileDigest {
    pub iface: u128,
    /// (item, body lo, body hi), by item
    holes: Vec<(u32, u32, u32)>,
    /// (item, the hole item whose body defines it), by item: its text is that body's
    nested_in: Vec<(u32, u32)>,
    /// token_origins sorted by position (binary search; else scanned whole)
    origins_sorted: bool,
    /// Eager expansion regions sorted by call site, shared across all body queries.
    regions: std::sync::OnceLock<Vec<(u32, u32, u32)>>,
    /// Ordered body spans and their location keys, only for files with cached panic sites.
    sites: std::sync::OnceLock<Vec<SiteBody>>,
}

pub(crate) struct SiteBody {
    pub item: ItemId,
    pub lo: u32,
    pub hi: u32,
    text: std::sync::OnceLock<Option<(u128, crate::lexer::TokenOffsets)>>,
}

impl SiteBody {
    pub(crate) fn tokens(&self, pf: &ParsedFile) -> Option<&(u128, crate::lexer::TokenOffsets)> {
        self.text.get_or_init(|| {
            let mut h = Sip128::new();
            crate::reload::hash_tokens(&mut h, pf, self.lo, self.hi);
            let tokens = crate::lexer::TokenOffsets::new(pf.bytes(self.lo, self.hi), pf.edition)?;
            Some((h.finish128(), tokens))
        }).as_ref()
    }
}

impl FileDigest {
    fn regions(&self, pf: &ParsedFile) -> &[(u32, u32, u32)] {
        self.regions.get_or_init(|| expansion_regions(pf))
    }

    fn hole(&self, item: u32) -> Option<(u32, u32)> {
        self.holes.binary_search_by_key(&item, |h| h.0).ok().map(|i| (self.holes[i].1, self.holes[i].2))
    }
    /// Every hole's span (deps.rs: the text outside the interface).
    pub(crate) fn hole_spans(&self) -> Vec<(u32, u32)> {
        self.holes.iter().map(|h| (h.1, h.2)).collect()
    }

    /// Include signatures (a track_caller shim may name its definition)
    /// and functions whose bodies are part of the interface. A nested item
    /// shares its outer item's coordinates even before lazy body parsing.
    pub(crate) fn site_bodies(&self, pf: &ParsedFile) -> &[SiteBody] {
        self.sites.get_or_init(|| {
            let reached = reached_items(&pf.ast);
            let mut spans = Vec::new();
            for (i, it) in pf.ast.items.iter().enumerate() {
                if reached[i] && matches!(it.kind, ItemKind::Fn(..) | ItemKind::Static(..) | ItemKind::Const(..))
                    && it.lo < it.hi && it.hi <= pf.src_len {
                    spans.push(SiteBody { item: ItemId(i as u32), lo: it.lo, hi: it.hi, text: Default::default() });
                }
            }
            spans.sort_unstable_by_key(|s| s.lo);
            spans
        })
    }
    /// The item whose hole defines item `item` (`item` itself when none does).
    pub(crate) fn hole_owner(&self, item: ItemId) -> u32 {
        match self.nested_in.binary_search_by_key(&item.0, |x| x.0) {
            Ok(k) => self.nested_in[k].1,
            Err(_) => item.0,
        }
    }
    /// The digest and its file's check extra (`check_extra`) as the check store keeps them
    /// (check_reuse.rs `KIND_FILE_DIGEST`).
    pub(crate) fn encode(&self, extra: u128) -> Vec<u8> {
        let mut out = Vec::with_capacity(41 + 12 * self.holes.len() + 8 * self.nested_in.len());
        out.extend_from_slice(&self.iface.to_le_bytes());
        out.extend_from_slice(&extra.to_le_bytes());
        out.push(self.origins_sorted as u8);
        out.extend_from_slice(&(self.holes.len() as u32).to_le_bytes());
        for &(i, lo, hi) in &self.holes { for x in [i, lo, hi] { out.extend_from_slice(&x.to_le_bytes()); } }
        out.extend_from_slice(&(self.nested_in.len() as u32).to_le_bytes());
        for &(i, h) in &self.nested_in { for x in [i, h] { out.extend_from_slice(&x.to_le_bytes()); } }
        out
    }

    /// `encode`'s digest and extra; None for a payload it did not write.
    pub(crate) fn decode(mut p: &[u8]) -> Option<(FileDigest, u128)> {
        fn take<'a>(p: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
            let (a, b) = (p.get(..n)?, p.get(n..)?);
            *p = b;
            Some(a)
        }
        let u32_ = |p: &mut &[u8]| -> Option<u32> { Some(u32::from_le_bytes(take(p, 4)?.try_into().ok()?)) };
        let iface = u128::from_le_bytes(take(&mut p, 16)?.try_into().ok()?);
        let extra = u128::from_le_bytes(take(&mut p, 16)?.try_into().ok()?);
        let origins_sorted = match take(&mut p, 1)?[0] { 0 => false, 1 => true, _ => return None };
        let n = u32_(&mut p)? as usize;
        let mut holes = Vec::with_capacity(n.min(p.len() / 12));
        for _ in 0..n { holes.push((u32_(&mut p)?, u32_(&mut p)?, u32_(&mut p)?)); }
        let n = u32_(&mut p)? as usize;
        let mut nested_in = Vec::with_capacity(n.min(p.len() / 8));
        for _ in 0..n { nested_in.push((u32_(&mut p)?, u32_(&mut p)?)); }
        p.is_empty().then_some((FileDigest { iface, holes, nested_in, origins_sorted, regions: Default::default(), sites: Default::default() }, extra))
    }

    /// The hole whose body defines item `item` (or `item`'s own hole): its span.
    pub(crate) fn body_span(&self, item: ItemId) -> Option<(u32, u32)> {
        let item = match self.nested_in.binary_search_by_key(&item.0, |x| x.0) {
            Ok(k) => self.nested_in[k].1,
            Err(_) => item.0,
        };
        self.hole(item)
    }
}

/// What compiled code can observe of a definition beyond its crate's interface.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ItemText {
    /// The interface states all of it.
    Interface,
    /// The outermost fn, static or const it is in. `nested`: that item's body defines it.
    Body { digest: relax_pool_wire::Digest32, nested: bool },
    /// Not attributable to one item. Only the whole crate's text stands for it.
    Unknown,
}

struct BodyText {
    lo: u32,
    hi: u32,
    digest: std::sync::OnceLock<relax_pool_wire::Digest32>,
}

/// The items of one parse that own code, each digested on first use.
pub(crate) struct BodyTexts {
    file: Arc<ParsedFile>,
    reached: Vec<bool>,
    items: Vec<BodyText>,
}

impl BodyTexts {
    pub(crate) fn new(file: &Arc<ParsedFile>) -> Self {
        let reached = reached_items(&file.ast);
        let mut items: Vec<_> = file.ast.items.iter().enumerate()
            .filter(|&(i, it)| reached[i] && owns_code(&it.kind) && it.lo < it.hi && it.hi as usize <= file.src.len())
            .map(|(_, it)| BodyText { lo: it.lo, hi: it.hi, digest: Default::default() }).collect();
        items.sort_unstable_by_key(|t| t.lo);
        Self { file: file.clone(), reached, items }
    }

    pub(crate) fn is_of(&self, file: &Arc<ParsedFile>) -> bool { Arc::ptr_eq(&self.file, file) }

    pub(crate) fn of(&self, item: ItemId) -> ItemText {
        let pf = &*self.file;
        let (Some(it), Some(&reached)) = (pf.ast.items.get(item.0 as usize), self.reached.get(item.0 as usize)) else { return ItemText::Unknown };
        if reached && !owns_code(&it.kind) { return ItemText::Interface; }
        // Token files name positions in other sources.
        if pf.token_input { return ItemText::Unknown; }
        let Some(text) = self.around(it.lo) else { return ItemText::Unknown };
        ItemText::Body { digest: *text.digest.get_or_init(|| self.digest(text)), nested: !reached }
    }

    /// The item that `pos` is written in, or that calls the macro it was expanded from.
    fn around(&self, mut pos: u32) -> Option<&BodyText> {
        for _ in 0..4096 {
            let k = self.items.partition_point(|t| t.lo <= pos);
            if let Some(text) = k.checked_sub(1).map(|k| &self.items[k]).filter(|t| pos < t.hi) { return Some(text); }
            match self.file.exp_map.floor(pos) {
                Some((_, (_, hi, call))) if pos <= hi && call != pos => pos = call,
                _ => return None,
            }
        }
        None
    }

    /// The bytes and where they start give every position the item's code can hold, also
    /// those of the macros it calls: each is reported at its call. What a macro expands to
    /// follows from its definition, which is interface text, and these bytes. The expansions
    /// themselves are left out: a body may not be parsed yet when its key is asked for.
    fn digest(&self, text: &BodyText) -> relax_pool_wire::Digest32 {
        let pf = &*self.file;
        let (line, column) = pf.location(text.lo);
        let mut at = Vec::new();
        for v in [u64::from(pf.diagnostic_pos(text.lo)), line as u64, column as u64] { at.extend_from_slice(&v.to_le_bytes()); }
        // A copied region counts its lines from another text.
        for &(at_, line, column) in &pf.line_origins.0 {
            for v in [at_, line, column] { at.extend_from_slice(&v.to_le_bytes()); }
        }
        super::pool_cert::key_of(b"relax-item-text-v1", &[&at, pf.bytes(text.lo, text.hi)])
    }
}

fn owns_code(kind: &ItemKind) -> bool {
    matches!(kind, ItemKind::Fn(..) | ItemKind::Static(..) | ItemKind::Const(..))
}

/// Everything code outside a file's bodies can take from it: its interface, the static
/// initializers and constant positions (`check_extra`), and each body whose hidden type
/// the signature gives away in a form `fn_hole` does not look for.
pub(crate) fn code_interface(pf: &ParsedFile, d: &FileDigest, places: &CratePlaces) -> relax_pool_wire::Digest32 {
    let mut hidden = Vec::new();
    for &(item, lo, hi) in &d.holes {
        let it = &pf.ast.items[item as usize];
        if matches!(it.kind, ItemKind::Fn(..)) && header_hides_type(pf, it.lo, lo) { hidden.push(pf.bytes(lo, hi)); }
    }
    let base = [d.iface.to_le_bytes(), check_extra(pf, places).to_le_bytes()].concat();
    let parts: Vec<_> = std::iter::once(&base[..]).chain(hidden).collect();
    super::pool_cert::key_of(b"relax-file-interface-v1", &parts)
}

/// A macro in a return type can expand to `impl Trait`, and a `gen fn` returns its own body.
pub(crate) fn header_hides_type(pf: &ParsedFile, lo: u32, hi: u32) -> bool {
    if lo >= hi { return true; }
    let src = pf.bytes(lo, hi);
    if !src.contains(&b'!') && !src.windows(3).any(|w| w == b"gen") { return false; }
    let (mut name, mut found) = (false, false);
    let ok = crate::lexer::semantic_tokens(src, pf.edition, |t| {
        found |= t.kind == T::Not && name || &src[t.lo as usize..t.hi as usize] == b"gen";
        name = matches!(t.kind, T::Ident | T::RawIdent);
    });
    found || ok.is_err()
}

fn text_range(pf: &ParsedFile) -> (u32, u32) {
    let lo = pf.toks.get(0).filter(|t| t.kind != T::Eof).map_or(0, |t| t.lo);
    // The text includes what item-level macros expanded to (it follows the authored bytes in
    // `src`): an item an invocation emits is keyed by its expansion's text like an authored
    // one, so editing inside the invocation (a `script_mod!` body, a macro_rules! call)
    // changes the keys of exactly the items it feeds. Only the authored end was used before,
    // which left every expanded item out of the interface and out of its fns' body holes.
    let hi = pf.src.len() as u32;
    (lo.min(hi), hi)
}

pub(crate) fn file_digest(pf: &ParsedFile) -> FileDigest {
    digest_into(pf, None)
}

impl super::Cache {
    pub(crate) fn digest_presence(&self) -> Vec<bool> {
        self.digests.iter().map(Option::is_some).collect()
    }

    /// The crate interface plus the bodies that define items outside it, reusing caller-supplied
    /// off-owner `FileDigest`s (such as background typeck) so the owner thread never digests files
    /// synchronously. A collected restore keeps the interface and makes each missing file digest
    /// on demand, only after the fingerprint miss.
    pub(crate) fn own_items_with(
        &mut self,
        u: &crate::jit::Unit,
        c: u32,
        precomputed: &crate::fxhash::HashMap<usize, Arc<FileDigest>>,
    ) -> Option<u128> {
        let mut h = Sip128::new();
        h.str("own-items");
        h.u128(*self.iface.get(c as usize)?);
        // how rustc is invoked on the crate, as the body key's own text has it
        h.u128(u.prog.crates.get(c as usize)?.context.fingerprint());
        // A restore can already hold files the original boot skipped. Their whole text, in
        // this crate and its dependencies, lives in late_view even when BOOT_SKIPPED is empty.
        h.u128(*self.late_view.get(c as usize)?);
        let prog = &u.prog;
        let skipped = crate::check::boot_skipped_paths(c);
        if prog.skipped_files.iter().any(|(&m, (path, _, _))| prog.mods[m as usize].krate == c && skipped.binary_search(path).is_err()) {
            return None;
        }
        for (f, &krate) in prog.file_crate.iter().enumerate() {
            if krate != c { continue; }
            let path = prog.file_paths.get(f)?;
            if skipped.binary_search(path).is_ok() { continue; }
            // A newly discovered child of a skipped module is in neither startup key.
            if f >= prog.boot_files && !prog.front_macro_fragments.contains(&f) && !self.late_memo.contains_key(&(f as u32)) { return None; }
            let missing = self.digests.get(f).is_none_or(Option::is_none);
            if missing {
                if let Some(d) = precomputed.get(&f) {
                    if self.digests.len() <= f { self.digests.resize(f + 1, None); }
                    self.digests[f] = Some(d.clone());
                }
            }
            let digest = self.digest_of(u, f)?;
            self.stats.item_file_digests += u64::from(missing);
            if digest.nested_in.is_empty() { continue; }
            h.str(&crate::dirs::anchored(path));
            let mut spans: Vec<_> = digest.nested_in.iter().map(|&(_, owner)| digest.hole(owner)).collect::<Option<_>>()?;
            spans.sort_unstable();
            spans.dedup();
            h.u32(spans.len() as u32);
            for (lo, hi) in spans {
                hash_tokens(&mut h, &prog.files[f], lo, hi);
            }
        }
        Some(h.finish128())
    }
}

/// The interface text of a file (holes marked `{..}`): RELAX_CACHE_IFACE diagnostics.
pub(crate) fn iface_text(pf: &ParsedFile) -> Vec<u8> {
    let mut v = Vec::new();
    digest_into(pf, Some(&mut v));
    v
}

/// By item: reached from the root through modules, impls and traits; the others are in bodies.
fn reached_items(ast: &crate::ast::Ast) -> Vec<bool> {
    let mut reached = vec![false; ast.items.len()];
    let mut stack: Vec<ItemId> = ast.root_items.iter().copied().collect();
    while let Some(i) = stack.pop() {
        let Some(r) = reached.get_mut(i.0 as usize) else { continue };
        if std::mem::replace(r, true) { continue; }
        match &ast.item(i).kind {
            ItemKind::Trait(r) => stack.extend_from_slice(ast.list(ast.row(*r).items)),
            ItemKind::Impl(r) => stack.extend_from_slice(ast.list(ast.row(*r).items)),
            ItemKind::ForeignMod(r) => stack.extend_from_slice(ast.list(ast.row(*r).items)),
            ItemKind::Mod(crate::ast::Opt::Some(items)) => stack.extend_from_slice(ast.list(*items)),
            _ => {}
        }
    }
    reached
}

/// Where the items in bodies were written or expanded: (position, item), by position.
fn nested_items(pf: &ParsedFile, reached: &[bool]) -> Vec<(u32, u32)> {
    let mut nested: Vec<(u32, u32)> = (0..reached.len()).filter(|&i| !reached[i]).map(|i| (pf.call_site(pf.ast.items[i].lo), i as u32)).collect();
    nested.sort_unstable();
    nested
}

/// The items `a..b` defines: a body may define items only it can name (their text is the body's);
/// an impl or a macro there is global (None: the body is then interface).
fn defined_in(ast: &crate::ast::Ast, nested: &[(u32, u32)], a: u32, b: u32) -> Option<Vec<u32>> {
    let k = nested.partition_point(|x| x.0 < a);
    let mut v = Vec::new();
    for &(p, i) in &nested[k..] {
        if p >= b { break; }
        if matches!(ast.items[i as usize].kind, ItemKind::Impl { .. } | ItemKind::MacroRules(_) | ItemKind::Mac(_)) { return None; }
        v.push(i);
    }
    Some(v)
}

/// A reached fn's body when it is a hole (no other item's check sees it), in the file's text
/// `lo..hi`: its span and the items it defines. Not a const or async fn's, not one that returns
/// `impl Trait`, not one that defines an impl or a macro. `check_extra` takes the same holes: a
/// body that is interface text is no plain body there either.
fn fn_hole(pf: &ParsedFile, it: &crate::ast::Item, lo: u32, hi: u32, nested: &[(u32, u32)]) -> Option<(u32, u32, Vec<u32>)> {
    let ast = &pf.ast;
    let ItemKind::Fn(sig, body, _) = &it.kind else { return None };
    let s = ast.fn_sig(*sig);
    if s.konst || s.asyncness { return None; }
    let (blo, bhi, eager) = match (&body.get(), s.lazy_body.get()) {
        (Some(b), _) => { let b = ast.block(*b); (b.lo, b.hi, true) }
        (None, Some(r)) if r.lo > 0 => (pf.tok(r.lo - 1).lo, pf.tok(r.hi).hi, false),
        _ => return None,
    };
    if blo < lo || bhi > hi || blo < it.lo || blo >= bhi || bhi > it.hi { return None; }
    if pf.returns_impl(it.lo, blo) { return None; }
    // the items the body defines (written there or expanded from there)
    let v = if eager { defined_in(ast, nested, blo, bhi)? } else { Vec::new() };
    Some((blo, bhi, v))
}

fn digest_into(pf: &ParsedFile, mut text: Option<&mut Vec<u8>>) -> FileDigest {
    let (lo, hi) = text_range(pf);
    let ast = &pf.ast;
    let reached = reached_items(ast);
    let nested = nested_items(pf, &reached);
    let mut holes = Vec::new();
    let mut nested_in = Vec::new();
    {
        for (i, it) in ast.items.iter().enumerate() {
            if !reached[i] { continue; }
            // a static's initializer runs in every run (its value is read at its address, never
            // folded into another fn's code): the initializer's own code only
            if let Some(e) = match &it.kind { ItemKind::Static(_, _, e) => e.get(), _ => None } {
                let elo = ast.expr(e).lo;
                if elo >= lo && it.hi <= hi && elo >= it.lo && elo < it.hi {
                    if let Some(v) = defined_in(ast, &nested, elo, it.hi) {
                        nested_in.extend(v.into_iter().map(|x| (x, i as u32)));
                        holes.push((i as u32, elo, it.hi));
                    }
                }
                continue;
            }
            let Some((blo, bhi, v)) = fn_hole(pf, it, lo, hi, &nested) else { continue };
            nested_in.extend(v.into_iter().map(|x| (x, i as u32)));
            holes.push((i as u32, blo, bhi));
        }
    }
    // the text of the file's items with their attributes (and the file's inner attributes);
    // not the text between them (comments, items a cfg removed), and not their order: items
    // mean the same in any order (macros may emit a file's statics in another order), except
    // macro definitions and item macros, which are scoped by their textual order
    let attr_span = |a: &crate::ast::Attr| -> Option<(u32, u32)> {
        (a.toks.hi > a.toks.lo).then(|| (pf.tok(a.toks.lo).lo, pf.tok(a.toks.hi - 1).hi))
    };
    let mut by_pos: Vec<(u32, u32)> = holes.iter().map(|x| (x.1, x.2)).collect();
    by_pos.sort_unstable();
    let src: &[u8] = &pf.src;
    // one item's segments, holes cut out: (hash, text)
    let piece = |segs: &mut Vec<(u32, u32)>, want_text: bool| -> (u128, Vec<u8>) {
        segs.retain(|&(a, b)| a >= lo && b <= hi && a < b);
        segs.sort_unstable();
        let mut h = Sip128::new();
        let mut t = Vec::new();
        let put = |h: &mut Sip128, t: &mut Vec<u8>, a: u32, b: u32| {
            hash_tokens(h, pf, a, b);
            if want_text { t.extend_from_slice(&src[a as usize..b as usize]); }
        };
        let mut done = 0u32;
        for &(a, b) in segs.iter() {
            let mut at = a.max(done);
            if at >= b { continue; }
            let k = by_pos.partition_point(|x| x.1 <= at);
            for &(ha, hb) in &by_pos[k..] {
                if ha >= b { break; }
                if ha >= at {
                    put(&mut h, &mut t, at, ha);
                    h.u8(0xff);
                    if want_text { t.extend_from_slice(b"{..}"); }
                    at = hb.min(b);
                }
            }
            if at < b { put(&mut h, &mut t, at, b); }
            h.u8(0xfe);
            done = b;
        }
        if want_text { t.push(b'\n'); }
        (h.finish128(), t)
    };
    let want_text = text.is_some();
    let mut free: Vec<(u128, Vec<u8>)> = Vec::new();
    let mut ordered: Vec<(u128, Vec<u8>)> = Vec::new();
    let mut segs: Vec<(u32, u32)> = ast.root_attrs.iter().filter_map(attr_span).collect();
    let mut item_segs: Vec<Vec<(u32, u32)>> = ast.root_items.iter().map(|&i| {
        let it = ast.item(i);
        let mut s: Vec<(u32, u32)> = ast.list(it.attrs).iter().filter_map(attr_span).collect();
        s.push((it.lo, it.hi));
        s
    }).collect();
    // Expansions of macros called inside an interface item (e.g. `include_str!` in a `const`,
    // or an item macro inside an `impl`/`mod`) sit past `it.hi` in `pf.src`: attach them to
    // their owning root item unless the call site lies inside a body hole.
    if !pf.exp_map.is_empty() && (!item_segs.is_empty() || !segs.is_empty()) {
        let mut root_ranges: Vec<(u32, u32, usize)> = ast.root_items.iter().enumerate().map(|(idx, &i)| {
            let it = ast.item(i);
            let rlo = item_segs[idx].iter().map(|s| s.0).min().unwrap_or(it.lo);
            (rlo, it.hi, idx)
        }).collect();
        root_ranges.sort_unstable();
        for (elo, ehi, cpos) in pf.exp_map.iter() {
            if elo >= ehi { continue; }
            let mut pos = cpos;
            for _ in 0..4096 {
                let hk = by_pos.partition_point(|x| x.1 <= pos);
                if hk < by_pos.len() && by_pos[hk].0 <= pos {
                    break;
                }
                let rk = root_ranges.partition_point(|x| x.1 <= pos);
                if rk < root_ranges.len() && root_ranges[rk].0 <= pos {
                    let (rlo, rhi, idx) = root_ranges[rk];
                    if elo < rlo || ehi > rhi {
                        item_segs[idx].push((elo, ehi));
                    }
                    break;
                }
                if segs.iter().any(|&(alo, ahi)| alo <= pos && pos < ahi) {
                    segs.push((elo, ehi));
                    break;
                }
                match pf.exp_map.floor(pos) {
                    Some((_, (_, rhi, next))) if pos <= rhi && next != pos => pos = next,
                    _ => break,
                }
            }
        }
    }
    ordered.push(piece(&mut segs, want_text));
    for (&i, mut segs) in ast.root_items.iter().zip(item_segs) {
        let it = ast.item(i);
        let p = piece(&mut segs, want_text);
        if matches!(it.kind, ItemKind::MacroRules(_) | ItemKind::Mac(_)) { ordered.push(p) } else { free.push(p) }
    }
    free.sort_unstable();
    let mut h = Sip128::new();
    h.str("iface-file");
    h.u32(free.len() as u32);
    for (x, t) in free.iter().chain(ordered.iter()) {
        h.u128(*x);
        if let Some(out) = text.as_deref_mut() { out.extend_from_slice(t); }
    }
    holes.sort_unstable_by_key(|x| x.0);
    nested_in.sort_unstable();
    nested_in.dedup_by_key(|x| x.0);
    let origins_sorted = pf.token_origins.sorted();
    let iface = h.finish128();
    FileDigest { iface, holes, nested_in, origins_sorted, regions: Default::default(), sites: Default::default() }
}

fn may_read_places(pf: &ParsedFile, places: &CratePlaces) -> bool {
    places.coarse || std::str::from_utf8(&pf.src)
        .map_or(true, |s| s.contains("caller") || places.names.iter().any(|n| s.contains(n.as_ref())))
}

/// Locations visible to constant evaluation outside ordinary function bodies.
/// The byte positions select a node in the graph and never enter its hash.
struct PlaceSite {
    token: u32,
    call: u32,
    location: [usize; 4],
}

fn place_sites(pf: &ParsedFile, places: &CratePlaces, in_body: impl Fn(u32) -> bool) -> Vec<PlaceSite> {
    let mut uses: Vec<_> = pf.ast.items.iter().filter(|it| matches!(it.kind, ItemKind::Use(_)) && it.lo < it.hi)
        .map(|it| (it.lo, it.hi)).collect();
    uses.sort_unstable();
    let mut use_reach = Vec::with_capacity(uses.len());
    for &(_, end) in &uses { use_reach.push(use_reach.last().copied().unwrap_or(0).max(end)); }
    let in_use = |pos| {
        let k = uses.partition_point(|u| u.0 <= pos);
        k > 0 && use_reach[k - 1] > pos
    };
    let mut sites = Vec::new();
    for (i, t) in pf.toks.iter().enumerate() {
        let Some(name) = ident_name(pf, t) else { continue };
        if !places.matches_ident(name) { continue; }
        let call = pf.call_site(t.lo);
        if in_body(call) { continue; }
        if name == "caller" && is_fmtmac_panic_caller(pf, i, t.lo) { continue; }
        if in_use(t.lo) || !can_reference_place_fn(pf, i) { continue; }
        let (tl, tc) = pf.location(t.lo);
        let (il, ic) = pf.location(enclosing_item_lo(pf, call));
        sites.push(PlaceSite { token: t.lo, call, location: [il, ic, tl, tc] });
    }
    sites
}

/// A reader may fold a constant's location into its own code. Include the
/// observation in the crate's interface and only the affected graph nodes.
#[derive(Default)]
pub(super) struct InterfacePositions {
    sites: Vec<PlaceSite>,
    coarse: Option<u128>,
}

impl InterfacePositions {
    pub(super) fn new(pf: &ParsedFile, dg: &FileDigest, places: &CratePlaces) -> Self {
        if !may_read_places(pf, places) { return Self::default(); }
        if places.coarse {
            return Self { sites: Vec::new(), coarse: Some(check_extra(pf, places)) };
        }
        let mut holes = dg.hole_spans();
        holes.sort_unstable();
        let sites = place_sites(pf, places, |p| {
            let k = holes.partition_point(|r| r.0 <= p);
            k > 0 && p < holes[k - 1].1
        });
        Self { sites, coarse: None }
    }

    pub(super) fn hash(&self, h: &mut Sip128, segments: Option<&[(u32, u32)]>) {
        if let Some(coarse) = self.coarse { h.u128(coarse); }
        for site in &self.sites {
            if segments.is_some_and(|s| !s.iter().any(|&(a, b)| (a..b).contains(&site.token) || (a..b).contains(&site.call))) { continue; }
            h.str("const-location");
            for value in site.location { h.u64(value as u64); }
        }
    }
}

/// What another crate's type check can read of a file that its interface hash (`FileDigest::iface`,
/// which the code keys share) leaves out; 0 when nothing. The check keys take it beside `iface`
/// (cache.rs dep_check_key, check_reuse.rs): the code keys follow a static through the item graph,
/// a crate's verdict does not.
/// - Every static with its initializer, and what its macros expanded to: a constant can read a static,
///   and a type above names the constant (`static S: usize = 3; pub const C: usize = S;`, then
///   `[u8; x::C]`).
/// - Where a constant can read its position (`places`): each identifier outside the hole bodies
///   that can give one (`CratePlaces::matches_ident`: `Location::caller()`, whose caller_location
///   evaluates to the call's line and column, or a `#[track_caller] const fn` that hands it on),
///   by its own line and column and those of the item it is written in. Every position in that item
///   follows from the item's start and its text, which the interface hashes; a body that gains a
///   line above the item moves both with no interface text changed, one below it moves neither.
///   The `caller` a built-in panic expands to is none (`is_fmtmac_panic_caller`). A crate that is
///   `coarse` hashes the places of the whole file instead. `line!()` and `column!()` need nothing:
///   they expand to their value's text, which the interface hashes.
///
/// The hole bodies are `digest_into`'s (`fn_hole`): an async fn's body, one that returns `impl
/// Trait` and one that defines an impl or a macro are interface text, and a position read there
/// (`fn f() -> impl Sized { [0u8; Location::caller().line() as usize] }`) is one another crate's
/// check reads.
pub(crate) fn check_extra(pf: &ParsedFile, crate_places: &CratePlaces) -> u128 {
    let ast = &pf.ast;
    // most files have neither: a static is an item, `caller` and a tracked fn's name are words of
    // the text (std's search)
    let any_static = ast.items.iter().any(|it| matches!(&it.kind, ItemKind::Static(_, _, e) if e.get().is_some()));
    let may_read_places = may_read_places(pf, crate_places);
    if !any_static && !may_read_places { return 0; }
    // the hole bodies (no constant evaluates one), sorted, with the furthest end so far: a
    // position is in one when a body starting before it ends after it
    let (lo, hi) = text_range(pf);
    let reached = reached_items(ast);
    let nested = nested_items(pf, &reached);
    let mut bodies: Vec<(u32, u32)> = ast.items.iter().enumerate()
        .filter_map(|(i, it)| if reached[i] { fn_hole(pf, it, lo, hi, &nested).map(|h| (h.0, h.1)) } else { None }).collect();
    bodies.sort_unstable();
    let mut reach = Vec::with_capacity(bodies.len());
    for &(_, b) in &bodies { reach.push(reach.last().copied().unwrap_or(0).max(b)); }
    let in_body = |p: u32| { let k = bodies.partition_point(|b| b.0 < p); k > 0 && reach[k - 1] > p };
    // the statics outside them with their initializers, as a set: each whole item, so that a value
    // stays paired with its static's name (two statics trading initializers is a change)
    let mut statics: Vec<(u32, u32)> = ast.items.iter().filter(|it| matches!(&it.kind, ItemKind::Static(_, _, e) if e.get().is_some()))
        .map(|it| (it.lo, it.hi))
        .filter(|&(a, b)| a < b && (b as usize) <= pf.src.len() && !in_body(pf.call_site(a))).collect();
    statics.sort_unstable();
    // the sites that can read a position: (item line, item column, token line, token column)
    let mut sites: Vec<[usize; 4]> = Vec::new();
    if may_read_places && !crate_places.coarse {
        sites.extend(place_sites(pf, crate_places, in_body).into_iter().map(|s| s.location));
        sites.sort_unstable();
        sites.dedup();
    }
    if statics.is_empty() && sites.is_empty() && !crate_places.coarse { return 0; }
    let mut h = Sip128::new();
    h.str("check-extra");
    // the file's expansions by call site (deps.rs region_closure), once for all its statics
    let regions = expansion_regions(pf);
    let mut hashed: Vec<u128> = statics.iter().map(|&(a, b)| span_hash(pf, &regions, a, b)).collect();
    hashed.sort_unstable();
    h.u32(hashed.len() as u32);
    for x in hashed { h.u128(x); }
    if crate_places.coarse {
        // A trait operation can call an unnamed tracked constant function. Its
        // position inside the item also matters, even when its tokens are unchanged.
        h.str("places");
        h.write(&pf.src);
        let mut at = |p: u32| { let (l, c) = pf.location(p); h.u64(l as u64); h.u64(c as u64); };
        for a in ast.root_attrs.iter() { if a.toks.hi > a.toks.lo { at(pf.tok(a.toks.lo).lo); } }
        for &i in ast.root_items.iter() {
            let it = ast.item(i);
            for a in ast.list(it.attrs) { if a.toks.hi > a.toks.lo { at(pf.tok(a.toks.lo).lo); } }
            at(it.lo);
        }
        for &(a, b) in bodies.iter().chain(&statics) { at(a); at(b); }
    } else if !sites.is_empty() {
        h.str("places-v3");
        h.u32(sites.len() as u32);
        for [il, ic, tl, tc] in sites { h.u64(tl as u64); h.u64(tc as u64); h.u64(il as u64); h.u64(ic as u64); }
    }
    h.finish128()
}

/// An identifier token's name, a raw one's without its `r#`; None for any other token.
fn ident_name(pf: &ParsedFile, t: crate::lexer::Tok) -> Option<&str> {
    if !matches!(t.kind, T::Ident | T::RawIdent) { return None; }
    let raw = pf.bytes(t.lo, t.hi);
    std::str::from_utf8(raw.strip_prefix(b"r#").unwrap_or(raw)).ok()
}

/// Neighbour tokens must belong to this authored source or the same macro expansion.
fn token_region(pf: &ParsedFile, pos: u32) -> Option<(u32, u32)> {
    if pos < pf.src_len { return Some((0, pf.src_len)); }
    let (_, (lo, hi, _)) = pf.exp_map.floor(pos)?;
    (pos >= lo && pos < hi).then_some((lo, hi))
}

fn prev_tok_kind(pf: &ParsedFile, mut i: usize, rlo: u32, rhi: u32) -> Option<T> {
    while i > 0 {
        i -= 1;
        let t = pf.toks.at(i);
        if t.kind == T::Eof || t.lo < rlo || t.hi > rhi { return None; }
        if !t.kind.is_trivia() { return Some(t.kind); }
    }
    None
}

fn next_tok_kind(pf: &ParsedFile, mut i: usize, rlo: u32, rhi: u32) -> Option<(usize, T)> {
    while i + 1 < pf.toks.len() {
        i += 1;
        let t = pf.toks.at(i);
        if t.kind == T::Eof || t.lo < rlo || t.hi > rhi { return None; }
        if !t.kind.is_trivia() { return Some((i, t.kind)); }
    }
    None
}

/// Excludes names in declarations, macros, path prefixes and field access. A tracked
/// function can also be taken as a value and called later, including inside a type.
fn can_reference_place_fn(pf: &ParsedFile, i: usize) -> bool {
    let Some((rlo, rhi)) = token_region(pf, pf.toks.at(i).lo) else { return true };
    let next = next_tok_kind(pf, i, rlo, rhi);
    let next_kind = next.map(|(_, k)| k);
    if matches!(next_kind, Some(T::Colon | T::Not)) { return false; }
    if let Some((j, T::PathSep)) = next {
        if !matches!(next_tok_kind(pf, j, rlo, rhi), Some((_, T::Lt | T::Shl))) { return false; }
    }
    let prev = prev_tok_kind(pf, i, rlo, rhi);
    if prev == Some(T::Dot) && !matches!(next_kind, Some(T::OpenParen | T::PathSep)) { return false; }
    !matches!(prev, Some(T::KwFn | T::KwStruct | T::KwEnum | T::KwTrait | T::KwType | T::KwMod
        | T::KwConst | T::KwStatic | T::KwLet | T::KwRef | T::KwFor | T::RArrow | T::Dollar))
}

/// The start of the innermost item that holds `cpos` and holds no other item (not a module, impl,
/// trait or extern block): every position in it follows from that start and its text. In a
/// container's header or between its items: the innermost container's start; in no item: `cpos`.
fn enclosing_item_lo(pf: &ParsedFile, cpos: u32) -> u32 {
    let (mut leaf, mut any): (Option<(u32, u32)>, Option<(u32, u32)>) = (None, None);
    for it in pf.ast.items.iter() {
        if it.lo > cpos || cpos >= it.hi { continue; }
        let container = matches!(it.kind, ItemKind::Mod(_) | ItemKind::Impl(_) | ItemKind::Trait(_) | ItemKind::ForeignMod(_));
        let slot = if container { &mut any } else { &mut leaf };
        if slot.is_none_or(|(lo, hi)| it.lo > lo || (it.lo == lo && it.hi < hi)) { *slot = Some((it.lo, it.hi)); }
    }
    leaf.or(any).map_or(cpos, |x| x.0)
}

/// Whether the `caller` token `tok_idx` at `pos` is the one a built-in panic expands to
/// (fmtmac.rs: `panic!`, `assert!`, `assert_eq!`, `assert_ne!`, their `debug_` forms,
/// `unreachable!`, `todo!`, `unimplemented!` end in `::CORE::panicking::panic_at(..,
/// ::CORE::panic::Location::caller())`, CORE the sysroot's core by its own name): it only names where the panic is, and an evaluation
/// that panics stores no verdict. A `caller` someone wrote is never one: an argument of such a
/// macro stays at its own position in the file's text, a `macro_rules!` or proc macro of the
/// same name expands into a region of its own table, and `CORE` is resolved as the sysroot crate
/// before crate-root lookup in every edition.
fn is_fmtmac_panic_caller(pf: &ParsedFile, tok_idx: usize, pos: u32) -> bool {
    if pos < pf.src_len { return false; }
    // (a table that is not sorted is searched whole)
    let in_rules = if pf.rules_exp.sorted() { pf.rules_exp.floor(pos).is_some_and(|(_, r)| pos >= r.0 && pos <= r.1) }
        else { pf.rules_exp.iter().any(|r| pos >= r.0 && pos <= r.1) };
    let in_proc_macro = if pf.pm_editions.sorted() { pf.pm_editions.floor(pos).is_some_and(|(_, r)| pos >= r.0 && pos <= r.1) }
        else { pf.pm_editions.iter().any(|r| pos >= r.0 && pos <= r.1) };
    if in_rules || in_proc_macro { return false; }
    let Some((_, (elo, ehi, _))) = pf.exp_map.floor(pos) else { return false };
    if pos < elo || pos >= ehi { return false; }
    // the generated end, all of it in the region: `, :: CORE :: panic :: Location :: caller ( ) )`
    if tok_idx < 8 || tok_idx + 3 >= pf.toks.len() { return false; }
    // (the sysroot's core by the name no crate can take: tokbuf.rs `core`)
    let core = relax_base::tokbuf::CORE.as_bytes();
    let ok_tok = |idx: usize, kind: T, text: Option<&[u8]>| -> bool {
        let t = pf.toks.at(idx);
        t.kind == kind && t.lo >= elo && t.hi <= ehi && text.is_none_or(|w| pf.bytes(t.lo, t.hi) == w)
    };
    if !(ok_tok(tok_idx - 8, T::Comma, None)
        && ok_tok(tok_idx - 7, T::PathSep, None)
        && ok_tok(tok_idx - 6, T::Ident, Some(core))
        && ok_tok(tok_idx - 5, T::PathSep, None)
        && ok_tok(tok_idx - 4, T::Ident, Some(b"panic"))
        && ok_tok(tok_idx - 3, T::PathSep, None)
        && ok_tok(tok_idx - 2, T::Ident, Some(b"Location"))
        && ok_tok(tok_idx - 1, T::PathSep, None)
        && ok_tok(tok_idx, T::Ident, Some(b"caller"))
        && ok_tok(tok_idx + 1, T::OpenParen, None)
        && ok_tok(tok_idx + 2, T::CloseParen, None)
        && ok_tok(tok_idx + 3, T::CloseParen, None))
    {
        return false;
    }
    // the call it ends is `:: CORE :: panicking :: panic_at (`: back from the comma to the
    // parenthesis it is an argument of, every token of the region
    let mut depth = 1i32;
    let mut j = tok_idx - 8;
    while j > 0 {
        j -= 1;
        let t = pf.toks.at(j);
        if t.kind == T::Eof { return false; }
        if t.kind == T::Interp { continue; }
        if t.lo < elo || t.hi > ehi { return false; }
        match t.kind {
            T::CloseParen => depth += 1,
            T::OpenParen => {
                depth -= 1;
                if depth == 0 {
                    return j >= 6
                        && ok_tok(j - 6, T::PathSep, None)
                        && ok_tok(j - 5, T::Ident, Some(core))
                        && ok_tok(j - 4, T::PathSep, None)
                        && ok_tok(j - 3, T::Ident, Some(b"panicking"))
                        && ok_tok(j - 2, T::PathSep, None)
                        && ok_tok(j - 1, T::Ident, Some(b"panic_at"));
                }
            }
            _ => {}
        }
    }
    false
}

fn expansion_regions(pf: &ParsedFile) -> Vec<(u32, u32, u32)> {
    let mut regions: Vec<_> = pf.exp_map.iter().map(|(a, b, c)| (c, a, b)).collect();
    regions.sort_unstable();
    regions
}

/// `lo..hi` and the macro expansions called from it (and from those), sorted.
fn spans_with_expansions(regions: &[(u32, u32, u32)], lo: u32, hi: u32) -> Vec<(u32, u32)> {
    let mut spans = vec![(lo, hi)];
    if !regions.is_empty() {
        spans.extend(super::deps::region_closure(regions, &[(lo, hi)]));
        spans.sort_unstable();
    }
    spans
}

/// Whether the hole body `lo..hi`, or a macro expansion called from it, holds an identifier that
/// can read a position (`CratePlaces::matches_ident`, all of them in a `coarse` crate) other than
/// a built-in panic's `caller`. check_bodies.rs asks for the bodies that hold an anonymous
/// constant: such a constant's value can be its line, with no byte of the body changed.
fn body_reads_places(pf: &ParsedFile, d: &FileDigest, lo: u32, hi: u32, crate_places: &CratePlaces) -> bool {
    if crate_places.coarse || lo >= hi || hi as usize > pf.src.len() { return true; }
    for (a, b) in spans_with_expansions(d.regions(pf), lo, hi) {
        if position_macro(pf, a, b) { return true; }
        let Ok(text) = std::str::from_utf8(pf.bytes(a, b)) else { return true };
        if !text.contains("caller") && !crate_places.names.iter().any(|n| text.contains(n.as_ref())) { continue; }
        for i in crate::reload::first_tok_at(&pf.toks, a)..pf.toks.len() {
            let t = pf.toks.at(i);
            if t.kind == T::Interp { continue; }
            if t.lo >= b { break; }
            if t.kind == T::LazyBody {
                // A skipped body has no parsed identifiers yet. Re-lex to exclude
                // names appearing only in trivia or literal text.
                let mut found = false;
                let ok = crate::lexer::semantic_tokens(pf.bytes(t.lo, t.hi), pf.edition, |mut tok| {
                    tok.lo += t.lo;
                    tok.hi += t.lo;
                    if ident_name(pf, tok).is_some_and(|name| crate_places.matches_ident(name)) { found = true; }
                });
                if found || ok.is_err() { return true; }
            } else if ident_name(pf, t).is_some_and(|name| crate_places.matches_ident(name)
                && can_reference_place_fn(pf, i) && !(name == "caller" && is_fmtmac_panic_caller(pf, i, t.lo))) {
                return true;
            }
        }
    }
    false
}

impl CratePlaces {
    /// `body_reads_places` of a body in a file of this crate.
    pub(crate) fn body_reads(&self, pf: &ParsedFile, d: &FileDigest, lo: u32, hi: u32) -> bool {
        body_reads_places(pf, d, lo, hi, self)
    }

    pub(crate) fn item_reads(&self, pf: &ParsedFile, d: &FileDigest, it: &crate::ast::Item) -> bool {
        if !self.body_reads(pf, d, it.lo, it.hi) { return false; }
        let ItemKind::Fn(sig, ..) = &it.kind else { return true };
        if self.coarse || pf.ast.fn_sig(*sig).konst || it.lo >= it.hi || it.hi as usize > pf.src.len() { return true; }
        // A runtime call of Location::caller or an observing tracked fn receives
        // a relocation. Retain the position when the item may also evaluate a
        // constant: inline const, array length, const argument, discriminant,
        // nested initializer or macro expansion (including line!/column!/file!).
        let mut possible = false;
        let ok = crate::lexer::semantic_tokens(pf.bytes(it.lo, it.hi), pf.edition, |t| {
            possible |= matches!(t.kind, T::KwConst | T::KwStatic | T::KwEnum | T::OpenBracket
                | T::Lt | T::Shl | T::Not | T::Pound);
        });
        possible || ok.is_err()
    }
}

/// The text of `lo..hi` and of the macro expansions called from it (and from those): `regions`,
/// the file's expansions by call site.
fn span_hash(pf: &ParsedFile, regions: &[(u32, u32, u32)], lo: u32, hi: u32) -> u128 {
    let mut h = Sip128::new();
    h.str("span");
    hash_tokens(&mut h, pf, lo, hi);
    if !regions.is_empty() {
        let mut exp = super::deps::region_closure(regions, &[(lo, hi)]);
        exp.sort_unstable();
        for (ea, eb) in exp {
            if ea < eb && (eb as usize) <= pf.src.len() {
                hash_tokens(&mut h, pf, ea, eb);
            }
        }
    }
    h.finish128()
}

/// Whether item `it` has `#[track_caller]`, also as an argument of a `cfg_attr`.
fn has_track_caller(pf: &ParsedFile, it: &crate::ast::Item) -> bool {
    pf.ast.list(it.attrs).iter().any(|a| a.toks.hi > a.toks.lo && match pf.tok_text(a.toks.lo) {
        "track_caller" => true,
        "cfg_attr" => (a.toks.lo + 1..a.toks.hi).any(|i| ident_name(pf, pf.tok(i)) == Some("track_caller")),
        _ => false,
    })
}

/// The `orig as alias` names of a use tree: both identifiers.
fn use_aliases(ast: &crate::ast::Ast, tree: &crate::ast::UseTree, out: &mut Vec<(crate::ast::Ident, crate::ast::Ident)>) {
    match tree {
        crate::ast::UseTree::Path(_, sub) => use_aliases(ast, ast.use_tree(*sub), out),
        crate::ast::UseTree::Group(list) => for t in ast.list(*list) { use_aliases(ast, t, out); },
        crate::ast::UseTree::Name(seg, alias) => if let Some(a) = alias.get() { out.push((ast.seg_name(*seg), a)); },
        crate::ast::UseTree::Glob => {}
    }
}

fn const_trait_impl(prog: &crate::program::Program, c: usize, sysroot: bool, preview: bool) -> bool {
    if sysroot { return false; }
    let ci = &prog.crates[c];
    let Some(root) = prog.mods.get(ci.root_mod as usize) else { return false };
    if preview {
        // A root replaced during collection must not seed the crate's OnceLock.
        return (root.file as usize) < prog.files.len()
            && relax_front::features::Features::read(prog, root.file, &ci.cfg).has("const_trait_impl");
    }
    ci.features(prog).has("const_trait_impl")
}

impl CrateFacts {
    /// Read one crate without consulting any dependency. Only the check store needs
    /// the attribute summary; the code cache asks just for the place facts.
    pub(crate) fn read(prog: &crate::program::Program, c: usize, files: &[usize], attributes: bool) -> Self {
        let sysroot = sysroot_crate(prog, c);
        Self::read_files(&prog.files, files, sysroot, const_trait_impl(prog, c, sysroot, false), attributes)
    }

    fn read_files(parsed: &[Arc<ParsedFile>], files: &[usize], sysroot: bool, const_trait_impl_feature: bool, attributes: bool) -> Self {
        let mut facts = Self { const_trait_impl_feature, ..Self::default() };
        // The place facts of the sysroot are none: of it only Location::caller gives a
        // location as a value, which every crate has. Its attribute bits are still read.
        if sysroot && !attributes { return facts; }
        let mut found = Vec::new();
        for &f in files {
            let pf = &parsed[f];
            if attributes { facts.attrs |= attribute_mask(pf); }
            if sysroot { continue; }
            let ast = &pf.ast;
            // by item, once the file has a tracked const fn: in a trait or a trait impl
            let mut in_trait: Option<Vec<bool>> = None;
            let mut regions: Option<Vec<(u32, u32, u32)>> = None;
            for (i, it) in ast.items.iter().enumerate() {
                match &it.kind {
                    ItemKind::Use(r) => {
                        use_aliases(ast, &ast.row(*r).tree, &mut found);
                        for (orig, to) in found.drain(..) {
                            let (orig, to) = (pf.text(orig), pf.text(to));
                            if to != "_" && to != orig { facts.renames.push((orig.into(), to.into())); }
                        }
                    }
                    ItemKind::Fn(sig, body, _) if ast.fn_sig(*sig).konst && has_track_caller(pf, it) => {
                        facts.tracked_local = true;
                        let in_trait = in_trait.get_or_insert_with(|| {
                            let mut v = vec![false; ast.items.len()];
                            for it in ast.items.iter() {
                                let items = match &it.kind {
                                    ItemKind::Trait(r) => ast.row(*r).items,
                                    ItemKind::Impl(r) if ast.row(*r).trait_.is_some() => ast.row(*r).items,
                                    _ => continue,
                                };
                                for x in ast.list(items) { if let Some(b) = v.get_mut(x.0 as usize) { *b = true; } }
                            }
                            v
                        });
                        if in_trait[i] { facts.coarse_local = true; continue; }
                        let mut tf = TrackedConstFn { name: pf.text(it.name).into(), observes: false, body_idents: Vec::new() };
                        match body.get() {
                            // (no body, or one not parsed: what it expands to is not known here)
                            None => tf.observes = true,
                            Some(b) => {
                                let b = ast.block(b);
                                let regions = regions.get_or_insert_with(|| expansion_regions(pf));
                                let spans = spans_with_expansions(regions, b.lo, b.hi);
                                'spans: for &(a, b) in &spans {
                                    for k in crate::reload::first_tok_at(&pf.toks, a)..pf.toks.len() {
                                        let t = pf.toks.at(k);
                                        if t.kind == T::Interp { continue; }
                                        let p = t.lo;
                                        if p >= b { break; }
                                        let Some(name) = ident_name(pf, t) else { continue };
                                        if name == "caller" && is_fmtmac_panic_caller(pf, k, p) { continue; }
                                        if name == "caller" || name == "caller_location" { tf.observes = true; break 'spans; }
                                        if !tf.body_idents.iter().any(|x| x.as_ref() == name) { tf.body_idents.push(name.into()); }
                                    }
                                }
                            }
                        }
                        facts.fns.push(tf);
                    }
                    _ => {}
                }
            }
        }
        facts
    }
}

/// The token predicates in item_checks::{duplicate_symbols, global_allocators_and_lang_items}.
/// Include items in published lazy parts. The allocator and panic checks only inspect
/// attributes starting in authored source; duplicate_symbols also sees expanded exports.
fn attribute_mask(pf: &ParsedFile) -> u8 {
    let mut mask = 0;
    for ast in std::iter::successors(Some(&pf.ast), |a| a.part.get().map(Box::as_ref)) {
        for it in ast.items.iter() {
            for a in pf.ast.list(it.attrs) {
                let (lo, hi) = (a.toks.lo, a.toks.hi);
                if hi <= lo { continue; }
                let first = if pf.tok_text(lo) == "unsafe" && hi - lo > 2 { lo + 2 } else { lo };
                mask |= match pf.tok_text(first) {
                    "no_mangle" => CrateFacts::HAS_EXPORT_SYM,
                    "export_name" if hi - first > 2 && pf.tok_text(first + 1) == "=" => CrateFacts::HAS_EXPORT_SYM,
                    "global_allocator" if pf.tok(lo).lo < pf.src_len => CrateFacts::HAS_GLOBAL_ALLOCATOR,
                    "panic_handler" if pf.tok(lo).lo < pf.src_len => CrateFacts::HAS_PANIC_HANDLER,
                    _ => 0,
                };
            }
        }
    }
    mask
}

/// Per crate: how a constant in it can read its own position (`CratePlaces`; `check_extra` and
/// check_bodies.rs ask it). `Location::caller` and `caller_location` are names every crate has.
/// Beyond them: the `#[track_caller] const fn`s of the crate and of the crates below it that read
/// the location they are handed as a value, in their own body or through another such fn they
/// call, and every `use .. as` name for one of these. A tracked const fn whose body only panics
/// with it (`debug_assert!` in `relax_api::assume`) is none: an evaluation that panics stores no
/// verdict. One in a trait or a trait impl, which an operator can call with no name written, and
/// any under `const_trait_impl` make the crate `coarse`. The sysroot's (core, alloc, std,
/// proc_macro, test) count for none: of them only Location::caller gives a location as a value;
/// the others read it to panic.
pub(crate) fn places_crates(prog: &crate::program::Program, facts: &[CrateFacts]) -> Vec<CratePlaces> {
    resolve_places(facts, |c| (!sysroot_crate(prog, c)).then_some(prog.crates[c].deps.as_slice()))
}

fn resolve_places<'a>(facts: &[CrateFacts], deps: impl Fn(usize) -> Option<&'a [(crate::program::Sym, u32)]>) -> Vec<CratePlaces> {
    use std::collections::BTreeSet;
    let n = facts.len();
    let mut coarse: Vec<bool> = facts.iter().map(|f| f.coarse_local).collect();
    let mut tracked: Vec<bool> = facts.iter().map(|f| f.tracked_local).collect();
    let mut names: Vec<BTreeSet<Box<str>>> = facts.iter().map(|f|
        f.fns.iter().filter(|tf| tf.observes).map(|tf| tf.name.clone()).collect()).collect();
    loop {
        let mut changed = false;
        for c in 0..n {
            let Some(deps) = deps(c) else { continue };
            for &(_, d) in deps {
                let d = d as usize;
                if d >= n || d == c { continue; }
                if coarse[d] && !coarse[c] { coarse[c] = true; changed = true; }
                if tracked[d] && !tracked[c] { tracked[c] = true; changed = true; }
                if !names[d].is_empty() {
                    let add: Vec<Box<str>> = names[d].iter().filter(|x| !names[c].contains(*x)).cloned().collect();
                    changed |= !add.is_empty();
                    names[c].extend(add);
                }
            }
            // `const_trait_impl`: a trait method call may be const, and may reach a tracked fn
            if tracked[c] && !coarse[c] && facts[c].const_trait_impl_feature { coarse[c] = true; changed = true; }
            for (orig, to) in &facts[c].renames {
                if (orig.as_ref() == "caller" || orig.as_ref() == "caller_location" || names[c].contains(orig)) && names[c].insert(to.clone()) { changed = true; }
            }
            for f in &facts[c].fns {
                if !names[c].contains(&f.name) && (coarse[c] || f.body_idents.iter().any(|x| names[c].contains(x))) {
                    changed |= names[c].insert(f.name.clone());
                }
            }
        }
        if !changed { break; }
    }
    coarse.into_iter().zip(names).map(|(coarse, names)| CratePlaces { coarse, names: names.into_iter().collect() }).collect()
}

pub(crate) fn live_places(prog: &crate::program::Program) -> Vec<CratePlaces> {
    live_places_for(prog, &vec![true; prog.crates.len()])
}

/// `live_places` for the crates `want` and the crates they depend on: the places of every
/// other crate are `CratePlaces::default`. The fixpoint of a crate reads only itself and its
/// dependencies, so the wanted crates' places are the ones `live_places` gives.
///
/// The facts read are kept in a one-program cache (per thread): the next call of the same
/// program, for another set of crates, reads only what it does not have yet. Across a check's
/// open, two passes ask for places (the interface fold and the check extras) over overlapping
/// crates.
/// Per-crate input identity for persisted `CrateFacts` (with `attributes == false`).
/// Returns `None` for any crate whose current files lack immutable front images so partial
/// restores can still reuse all unchanged retained crates.
pub(crate) fn crate_facts_inputs(prog: &crate::program::Program, files: &[Vec<usize>]) -> Option<Vec<Option<u128>>> {
    if prog.has_edit_versions() || prog.files.len() != prog.file_crate.len() {
        return None;
    }
    let n = prog.crates.len();
    let mut out = Vec::with_capacity(n);
    for c in 0..n {
        let sysroot = sysroot_crate(prog, c);
        let mut h = Sip128::new();
        h.str("crate-facts-v1");
        h.u8(sysroot as u8);
        if sysroot {
            out.push(Some(h.finish128()));
            continue;
        }
        h.u8(const_trait_impl(prog, c, false, false) as u8);
        let group = &files[c];
        h.u64(group.len() as u64);
        let mut ok = true;
        for &f in group {
            let pf = &prog.files[f];
            let Some(image) = pf.image.as_ref() else { ok = false; break; };
            h.str(&image.store);
            h.u128(image.key);
            match pf.part.get() {
                Some(part) => {
                    if part.next.get().is_some() { ok = false; break; }
                    let Some(pimg) = part.image.as_ref() else { ok = false; break; };
                    h.u8(1);
                    h.str(&pimg.store);
                    h.u128(pimg.key);
                }
                None => h.u8(0),
            }
            h.u32(pf.src_len);
            h.u64(pf.ast.items.len() as u64);
            h.u64(pf.toks.len() as u64);
        }
        out.push(ok.then(|| h.finish128()));
    }
    Some(out)
}

pub(crate) fn live_places_for(prog: &crate::program::Program, want: &[bool]) -> Vec<CratePlaces> {
    let n = prog.crates.len();
    let mut needed = vec![false; n];
    for (c, slot) in needed.iter_mut().enumerate() { *slot = want.get(c).copied().unwrap_or(false); }
    // A crate's place fixpoint reads only itself and its transitive dependencies.
    loop {
        let mut changed = false;
        for c in 0..n {
            if !needed[c] { continue; }
            for &(_, d) in &prog.crates[c].deps {
                if let Some(slot) = needed.get_mut(d as usize) {
                    if !*slot {
                        *slot = true;
                        changed = true;
                    }
                }
            }
        }
        if !changed { break; }
    }
    if !needed.iter().any(|&x| x) { return vec![CratePlaces::default(); n]; }
    let mut facts: Vec<CrateFacts> = (0..n).map(|_| CrateFacts::default()).collect();
    let mut have = vec![false; n];
    let key = FACTS.with(|cell| {
        let mut cell = cell.borrow_mut();
        let hit = cell.as_ref().is_some_and(|c| c.key.matches(prog));
        if !hit {
            *cell = Some(FactsCache { key: std::sync::Arc::new(FactsProgramKey::of(prog)), facts: (0..n).map(|_| None).collect() });
        }
        let cache = cell.as_mut().unwrap();
        for c in 0..n {
            if !needed[c] { continue; }
            if let Some(f) = cache.facts[c].take() { facts[c] = f; have[c] = true; }
        }
        cache.key.clone()
    });
    let mut missing: Vec<usize> = (0..n).filter(|&c| needed[c] && !have[c]).collect();
    if !missing.is_empty() {
        let mut files = crate::check_reuse::files_by_crate(prog);
        for group in &mut files { group.retain(|&f| prog.is_current_version(f as u32)); }
        let fact_inputs = crate_facts_inputs(prog, &files);
        if let Some(inputs) = &fact_inputs {
            let saved = prog.boot_crate_facts.lock().unwrap();
            if !saved.is_empty() {
                for &c in &missing {
                    let Some(want_key) = inputs[c] else { continue };
                    let Some((prior, bytes)) = saved.get(c) else { continue };
                    if *prior == want_key && !bytes.is_empty() {
                        if let Some(decoded) = CrateFacts::decode(bytes) {
                            facts[c] = decoded;
                            have[c] = true;
                        }
                    }
                }
            }
        }
        missing.retain(|&c| !have[c]);
        if !missing.is_empty() {
            let read = interface_pass(missing.len(), |i| CrateFacts::read(prog, missing[i], &files[missing[i]], false));
            for (&c, f) in missing.iter().zip(read) { facts[c] = f; have[c] = true; }
        }
        if let Some(inputs) = &fact_inputs {
            let mut saved = prog.boot_crate_facts.lock().unwrap();
            if saved.len() < n { saved.resize(n, (0, Vec::new())); }
            for c in 0..n {
                if !have[c] { continue; }
                let Some(k) = inputs[c] else { continue };
                if saved[c].0 != k || saved[c].1.is_empty() {
                    saved[c] = (k, facts[c].encode());
                }
            }
        }
    }
    let places = places_crates(prog, &facts);
    FACTS.with(|cell| {
        let mut cell = cell.borrow_mut();
        if let Some(cache) = cell.as_mut().filter(|c| std::sync::Arc::ptr_eq(&c.key, &key)) {
            for c in 0..n {
                if needed[c] && have[c] { cache.facts[c] = Some(std::mem::take(&mut facts[c])); }
            }
        }
    });
    places
}

thread_local! {
    /// The crate facts of one program, by crate: valid for exactly the inputs they were read
    /// from (`FactsFileKey` holds `Weak<ParsedFile>` so the `ArcInner` control block prevents
    /// ABA reuse while allowing all `ParsedFile` AST/source allocations to drop with `Program`).
    static FACTS: std::cell::RefCell<Option<FactsCache>> = std::cell::RefCell::new(None);
}

struct FactsCache {
    key: std::sync::Arc<FactsProgramKey>,
    facts: Vec<Option<CrateFacts>>,
}

/// Everything `CrateFacts::read` and `places_crates` read of a program, compared without
/// allocating on cache hit and without pinning `ParsedFile` payloads past `Program` drop.
struct FactsProgramKey {
    crates: Vec<FactsCrateKey>,
    files: Vec<FactsFileKey>,
    file_crate: Vec<u32>,
    current: Vec<bool>,
}

struct FactsCrateKey {
    name: String,
    deps: Vec<(String, u32)>,
    root_file: u32,
    edition: u16,
    proc_macro: bool,
    cfg: Vec<String>,
}

/// A file by weak `Arc` identity, with the shape of its parse (an item macro expansion appends items).
struct FactsFileKey {
    file: std::sync::Weak<ParsedFile>,
    items: usize,
    src_len: u32,
    toks: usize,
}

impl FactsProgramKey {
    fn of(prog: &crate::program::Program) -> Self {
        Self {
            crates: prog.crates.iter().map(|ci| FactsCrateKey {
                name: prog.syms.str(ci.name).to_string(),
                deps: ci.deps.iter().map(|&(a, d)| (prog.syms.str(a).to_string(), d)).collect(),
                root_file: prog.mods.get(ci.root_mod as usize).map_or(u32::MAX, |m| m.file),
                edition: ci.edition,
                proc_macro: ci.proc_macro,
                cfg: ci.cfg.set.clone(),
            }).collect(),
            files: prog.files.iter().map(|pf| FactsFileKey {
                file: std::sync::Arc::downgrade(pf), items: pf.ast.items.len(), src_len: pf.src_len, toks: pf.toks.len(),
            }).collect(),
            file_crate: prog.file_crate.clone(),
            current: (0..prog.files.len()).map(|f| prog.is_current_version(f as u32)).collect(),
        }
    }

    fn matches(&self, prog: &crate::program::Program) -> bool {
        if self.crates.len() != prog.crates.len()
            || self.files.len() != prog.files.len()
            || self.file_crate != prog.file_crate
        {
            return false;
        }
        for (ck, ci) in self.crates.iter().zip(&prog.crates) {
            let root_file = prog.mods.get(ci.root_mod as usize).map_or(u32::MAX, |m| m.file);
            if ck.name != prog.syms.str(ci.name)
                || ck.root_file != root_file
                || ck.edition != ci.edition
                || ck.proc_macro != ci.proc_macro
                || ck.cfg != ci.cfg.set
                || ck.deps.len() != ci.deps.len()
                || !ck.deps.iter().zip(&ci.deps).all(|((n, d), &(a, d2))| *d == d2 && n == prog.syms.str(a))
            {
                return false;
            }
        }
        for (f, (fk, pf)) in self.files.iter().zip(&prog.files).enumerate() {
            if self.current[f] != prog.is_current_version(f as u32)
                || fk.file.strong_count() == 0
                || !std::ptr::eq(fk.file.as_ptr(), std::sync::Arc::as_ptr(pf))
                || fk.items != pf.ast.items.len()
                || fk.src_len != pf.src_len
                || fk.toks != pf.toks.len()
            {
                return false;
            }
        }
        true
    }
}

/// Per crate of `want`: its files' `check_extra` in one hash (0: none), by path: the boot's files,
/// as `crate_ifaces` takes them. The sysroot's are 0: its text is the Relax build's, which every
/// check key holds (`cfg`).
pub(crate) fn crate_check_extras(prog: &crate::program::Program, want: &[bool]) -> Vec<u128> {
    let n = prog.crates.len();
    let places = live_places_for(prog, want);
    let mut files = Vec::new();
    for f in 0..prog.boot_files.min(prog.files.len()) {
        if prog.front_macro_fragments.contains(&f) { continue; }
        let Some(&c) = prog.file_crate.get(f) else { continue };
        let c = c as usize;
        if c >= n || !want.get(c).copied().unwrap_or(false) || sysroot_crate(prog, c) { continue; }
        files.push((f, c));
    }
    let extras = file_check_extras(&prog.files, &files, &places);
    let mut per: Vec<Option<Sip128>> = (0..n).map(|_| None).collect();
    for ((f, c), x) in files.into_iter().zip(extras) {
        if x == 0 { continue; }
        let h = per[c].get_or_insert_with(|| { let mut h = Sip128::new(); h.str("crate-check-extra"); h });
        h.str(&crate::dirs::anchored(prog.file_paths.get(f).map_or("", |p| p.as_str())));
        h.u128(x);
    }
    per.into_iter().map(|h| h.map_or(0, |h| h.finish128())).collect()
}

/// Computes the selected files' extras on the pool, in the order of `files`.
fn file_check_extras(parsed: &[std::sync::Arc<ParsedFile>], files: &[(usize, usize)], places: &[CratePlaces]) -> Vec<u128> {
    interface_pass(files.len(), |i| {
        let (f, c) = files[i];
        check_extra(&parsed[f], &places[c])
    })
}

/// The hash of fn item `item`'s body (a static's initializer) when it is a hole (not in the
/// interface).
pub(crate) fn body_hash(pf: &ParsedFile, d: &FileDigest, item: ItemId) -> Option<u128> {
    hash_body(pf, d, item, false)
}

/// The own source a pool family key stands on for fn item `item` (cache/pool_cert.rs
/// `OwnInputProof`), known before lowering: its body text with the expansions it calls (for an item
/// a body defines, that owner body: `body_hash`), then its file's interface text (its signature,
/// attributes and the items written beside it). None: no body text to hash (an interface fn, a
/// lazily parsed part not parsed yet), so no warm key is named for it without lowering.
pub(crate) fn own_input_parts(pf: &ParsedFile, d: &FileDigest, item: ItemId) -> Option<Vec<(super::pool_cert::OwnPart, u128)>> {
    use super::pool_cert::OwnPart;
    let body = body_hash(pf, d, item)?;
    let nested = d.nested_in.binary_search_by_key(&item.0, |x| x.0).is_ok();
    Some(vec![(if nested { OwnPart::OwnerBody } else { OwnPart::Body }, body), (OwnPart::Interface, d.iface)])
}

/// `body_hash`; with `no_include`, None for a body that includes a file (an `include!` in its
/// text or in an expansion it calls).
fn hash_body(pf: &ParsedFile, d: &FileDigest, item: ItemId, no_include: bool) -> Option<u128> {
    // an item a body defines: that body's text
    let item = match d.nested_in.binary_search_by_key(&item.0, |x| x.0) {
        Ok(k) => ItemId(d.nested_in[k].1),
        Err(_) => item,
    };
    let (lo, hi) = d.hole(item.0)?;
    // A block-scoped item's identity uses its owner and ordinal (stable::block_place).
    Some(hash_text(pf, d, "body", lo, hi, no_include)?.finish128())
}

/// The hash of the text `lo..hi` (`what` its kind) with what the macros it calls expanded to;
/// with `no_include`, None for text that includes a file.
fn hash_text(pf: &ParsedFile, d: &FileDigest, what: &str, lo: u32, hi: u32, no_include: bool) -> Option<Sip128> {
    let includes = |text: &[u8]| no_include && super::deps::invokes_include(text);
    if includes(&pf.src[lo as usize..hi as usize]) { return None; }
    let mut h = Sip128::new();
    h.str(what);
    hash_tokens(&mut h, pf, lo, hi);
    if !pf.exp_map.is_empty() {
        let mut exp = super::deps::region_closure(d.regions(pf), &[(lo, hi)]);
        if !exp.is_empty() {
            exp.sort_unstable();
            h.u8(0xfd);
            for (ea, eb) in exp {
                if ea < eb && (eb as usize) <= pf.src.len() {
                    if includes(&pf.src[ea as usize..eb as usize]) { return None; }
                    hash_tokens(&mut h, pf, ea, eb);
                    h.u8(0xfc);
                }
            }
        }
    }
    Some(h)
}

/// The hash of fn item `item`'s body when no other item's check sees it (check_bodies.rs keys a
/// stored body verdict by it): a hole (`body_hash`), and for a fn a hole body defines, one that is
/// not const, not async and returns no `impl Trait` (its body is the hole's text). None for a body
/// that includes a file: the front counts that read as the crate's interface, not the body's
/// (Parser::late_flags), so the body is checked in every check of its crate.
fn hole_body_hash(pf: &ParsedFile, d: &FileDigest, item: ItemId) -> Option<u128> {
    let ast = &pf.ast;
    let it = ast.items.get(item.0 as usize)?;
    let ItemKind::Fn(sig, body, _) = &it.kind else { return None };
    if d.nested_in.binary_search_by_key(&item.0, |x| x.0).is_ok() {
        let s = ast.fn_sig(*sig);
        if s.konst || s.asyncness { return None; }
        let blo = match (&body.get(), s.lazy_body.get()) {
            (Some(b), _) => ast.block(*b).lo,
            (None, Some(r)) if r.lo > 0 => pf.tok(r.lo - 1).lo,
            _ => return None,
        };
        if pf.returns_impl(it.lo, blo) { return None; }
    } else {
        d.hole(item.0)?;
    }
    hash_body(pf, d, item, true)
}

/// A stored body verdict's part of fn item `item`'s key (check_bodies.rs): its body's hash, the
/// span of the text it hashes, whether its parse can do more than build its own tree (`expand`)
/// and whether that text is interface text (`iface`: no hole, check_bodies.rs `Bodies::iface`).
pub(crate) struct OwnerBody {
    pub(crate) hash: u128,
    pub(crate) span: (u32, u32),
    pub(crate) expand: bool,
    pub(crate) iface: bool,
}

/// `hole_body_hash`'s bodies, and those of the fns whose body is interface text for their
/// signature alone (`fn_hole`: a const or async fn, one that returns `impl Trait`): callers see
/// that text, so the crate's body base already holds it (check_reuse.rs `body_base`), and its own
/// text hash keys it as a hole's does. Not one nested in a body, nor one that defines an impl or
/// a macro (interface by its effect), nor one that includes a file.
pub(crate) fn owner_body_hash(pf: &ParsedFile, d: &FileDigest, item: ItemId) -> Option<OwnerBody> {
    if let Some(hash) = hole_body_hash(pf, d, item) {
        let span = d.body_span(item)?;
        return Some(OwnerBody { hash, span, expand: may_expand(pf, span), iface: false });
    }
    if d.nested_in.binary_search_by_key(&item.0, |x| x.0).is_ok() || d.hole(item.0).is_some() { return None; }
    let ast = &pf.ast;
    let it = ast.items.get(item.0 as usize)?;
    let ItemKind::Fn(sig, body, _) = &it.kind else { return None };
    let s = ast.fn_sig(*sig);
    let (blo, bhi) = match (&body.get(), s.lazy_body.get()) {
        (Some(b), _) => { let b = ast.block(*b); (b.lo, b.hi) }
        (None, Some(r)) if r.lo > 0 => (pf.tok(r.lo - 1).lo, pf.tok(r.hi).hi),
        _ => return None,
    };
    if blo < it.lo || blo >= bhi || bhi > it.hi || bhi as usize > pf.src.len() { return None; }
    if !(s.konst || s.asyncness || pf.returns_impl(it.lo, blo)) { return None; }
    let expand = may_expand(pf, (blo, bhi));
    let h = hash_text(pf, d, "iface-body", blo, bhi, true)?;
    Some(OwnerBody { hash: h.finish128(), span: (blo, bhi), expand, iface: true })
}

/// Whether the parse of the body text `lo..hi` can do more than build that body's own tree:
/// it calls a macro (a name before `!`: `include_str!`, `env!`, `cfg!`, `macro_rules!` ..),
/// carries an attribute, or may define an item (an item keyword, `union`). A body with none
/// reads no late input, writes no expansion record and defines no definition when it is
/// parsed (check.rs: a replayed one is not parsed then). Text the file's tokens do not cover
/// whole (an expansion's): true.
pub(crate) fn may_expand(pf: &ParsedFile, (lo, hi): (u32, u32)) -> bool {
    let n = pf.toks.len();
    let (mut a, mut b) = (0usize, n);
    while a < b {
        let mid = (a + b) / 2;
        match pf.toks.get(mid) { Some(t) if t.lo < lo => a = mid + 1, _ => b = mid }
    }
    if pf.toks.get(a).is_none_or(|t| t.lo != lo) { return true; }
    let mut prev = T::Eof;
    let mut end = lo;
    for t in pf.toks.iter_from(a) {
        if t.lo >= hi { break; }
        match t.kind {
            T::Not if prev == T::Ident => return true,
            // (a `*const` pointer type is no item; an inline `const` block is an anonymous constant)
            T::KwConst if prev != T::Star => return true,
            T::Pound | T::Interp | T::KwFn | T::KwStruct | T::KwEnum | T::KwTrait | T::KwImpl | T::KwUse | T::KwMod
                | T::KwStatic | T::KwType | T::KwExtern => return true,
            // (`union U`, `auto trait`: a contextual keyword before a name)
            T::Ident if prev == T::Ident => return true,
            _ => {}
        }
        prev = t.kind;
        end = t.hi;
    }
    end != hi
}

/// For an item a body defines (a local struct, fn, static): that body's hash. Types made of
/// such an item (an instance's type arguments) take it into their keys.
pub(crate) fn nested_body_hash(pf: &ParsedFile, d: &FileDigest, item: ItemId) -> Option<u128> {
    d.nested_in.binary_search_by_key(&item.0, |x| x.0).ok()?;
    body_hash(pf, d, item)
}

/// Lazy bodies have no expansion text yet. Match the macro tokens, not
/// identifiers in strings or comments, without opening the body.
fn position_macro(pf: &ParsedFile, lo: u32, hi: u32) -> bool {
    let src = pf.bytes(lo, hi);
    if !src.contains(&b'!') { return false; }
    let mut name = false;
    let mut found = false;
    let result = crate::lexer::semantic_tokens(src, pf.edition, |t| {
        if t.kind == T::Not && name { found = true; }
        let bytes = &src[t.lo as usize..t.hi as usize];
        name = matches!(t.kind, T::Ident | T::RawIdent) &&
            matches!(bytes.strip_prefix(b"r#").unwrap_or(bytes), b"line" | b"column" | b"file");
    });
    found || result.is_err()
}

/// Only a compile-time observation of a location belongs in the code key.
/// A panic's implicit caller is a relocation. Position-dependent constants
/// also observe edits *inside* the item, which its token digest omits.
pub(super) fn pos_digest(pf: &ParsedFile, d: &FileDigest, item: ItemId, places: Option<&CratePlaces>) -> Option<u128> {
    let it = pf.ast.items.get(item.0 as usize)?;
    if places.is_some_and(|p| !p.item_reads(pf, d, it)) {
        return None;
    }
    let mut h = Sip128::new();
    h.str("pos");
    h.write(pf.bytes(it.lo, it.hi));
    let (l, c) = pf.location(it.lo);
    h.u64(l as u64);
    h.u64(c as u64);
    if !pf.token_input {
        return Some(h.finish128());
    }
    // positions without an authored origin report the end of the authored file
    let (l, c) = pf.line_col(pf.src_len);
    h.u64(l as u64);
    h.u64(c as u64);
    let origins = &pf.token_origins;
    let inside = |o: &crate::source::TokenOrigin| o.lo >= it.lo && o.lo <= it.hi;
    // the rows to look at: those with lo in it.lo..=it.hi when the table is sorted, else all
    let slice = || -> Box<dyn Iterator<Item = crate::source::TokenOrigin> + '_> {
        if d.origins_sorted {
            let a = if it.lo == 0 { 0 } else { origins.count_le(it.lo - 1) };
            let b = origins.count_le(it.hi);
            Box::new(origins.iter_from(a).take(b.max(a) - a))
        } else {
            Box::new(origins.iter())
        }
    };
    // per authored file: the span the tokens come from
    let mut spans: Vec<(u32, u32, u32)> = Vec::new();
    for o in slice().filter(inside) {
        match spans.iter_mut().find(|s| s.0 == o.source.file) {
            Some(s) => { s.1 = s.1.min(o.source.lo); s.2 = s.2.max(o.source.hi); }
            None => spans.push((o.source.file, o.source.lo, o.source.hi)),
        }
    }
    // each token's place relative to its span
    for o in slice().filter(inside) {
        let k = spans.iter().position(|s| s.0 == o.source.file).unwrap_or(0);
        h.u32(k as u32);
        h.u32(o.lo - it.lo);
        h.u32(o.source.lo - spans[k].1);
        h.u32(o.source.hi.saturating_sub(spans[k].1));
    }
    // each span: its file, start line/column and its line breaks (so every relative offset
    // in it has one line/column)
    for (file, lo, hi) in spans {
        let source = if file == 0 { None } else { pf.sources.as_ref().and_then(|s| s.get(file).ok()) };
        match source {
            Some(sf) => {
                h.str(&crate::dirs::anchored(&sf.path));
                let (l, c) = sf.line_col(lo);
                h.u64(l as u64);
                h.u64(c as u64);
                let starts = sf.lines.get_or_init(|| crate::source::line_starts(&sf.src));
                let a = starts.partition_point(|&s| s <= lo);
                let b = starts.partition_point(|&s| s <= hi);
                for &s in &starts[a..b.max(a)] { h.u32(s - lo); }
            }
            None => {
                // the lowered file's own text
                h.str("");
                h.u32(lo);
                h.u32(hi);
            }
        }
    }
    Some(h.finish128())
}

/// Per crate: its interface fingerprint -- its own files' interface hashes and its
/// dependencies' interface fingerprints. A proc-macro crate's whole fingerprint (its fn bodies
/// make the expansions of every crate that uses it).
pub(super) fn crate_ifaces(prog: &crate::program::Program, fps: &[u128], digests: &[Option<Arc<FileDigest>>], positions: Option<Vec<InterfacePositions>>) -> Vec<u128> {
    fold_interfaces(prog, fps, digests, &[], &|_| None, positions)
}

/// `crate_ifaces` when the first crates' interfaces are `known` (a partial collected restore keeps
/// them): only the other crates' files need digests.
pub(crate) fn crate_ifaces_from(prog: &crate::program::Program, fps: &[u128], digests: &[Option<std::sync::Arc<FileDigest>>], known: &[u128]) -> Vec<u128> {
    crate_ifaces_keeping(prog, fps, digests, &[], &|c| known.get(c).copied())
}

/// `crate_ifaces` with the interfaces `known` gives kept: only the other crates' files need digests.
/// `added`: the files of modules live edits added (Program::edit_added_files), after the boot's.
pub(crate) fn crate_ifaces_keeping(prog: &crate::program::Program, fps: &[u128], digests: &[Option<std::sync::Arc<FileDigest>>], added: &[u32], known: &dyn Fn(usize) -> Option<u128>) -> Vec<u128> {
    fold_interfaces(prog, fps, digests, added, known, None)
}

fn fold_interfaces(prog: &crate::program::Program, fps: &[u128], digests: &[Option<Arc<FileDigest>>],
    added: &[u32], known: &dyn Fn(usize) -> Option<u128>, prepared: Option<Vec<InterfacePositions>>) -> Vec<u128> {
    let nc = prog.crates.len();
    let mut per: Vec<Sip128> = (0..nc)
        .map(|c| {
            let ci = &prog.crates[c];
            let mut h = crate::crate_image::fingerprint_head(prog.syms.str(ci.name), ci.root_path(), ci.edition, ci.proc_macro, &ci.cfg.set);
            h.str("iface");
            if ci.proc_macro {
                h.u128(fps.get(c).copied().unwrap_or(0));
            }
            h
        })
        .collect();
    // the boot's files (a program restored with the files the lazy selection skipped loaded keeps
    // the interfaces, and code keys, of the boot that recorded its code), and those of the
    // modules live edits added: they are the edited text's
    let added = added.iter().map(|&f| f as usize).filter(|&f| f >= prog.boot_files);
    let mut out = vec![0u128; nc];
    let mut done = vec![false; nc];
    for c in 0..nc {
        if let Some(k) = known(c) { out[c] = k; done[c] = true; }
    }
    let mut files = Vec::new();
    for i in (0..prog.boot_files.min(digests.len())).chain(added) {
        if prog.front_macro_fragments.contains(&i) { continue; }
        let (Some(&c), Some(d)) = (prog.file_crate.get(i), digests.get(i).and_then(|d| d.as_ref())) else { continue };
        if done.get(c as usize) != Some(&false) { continue; }
        let f = prog.current_versions().get(&(i as u32)).copied().unwrap_or(i as u32);
        files.push((i, c as usize, f as usize, d));
    }
    // Position reads depend on the transitive set of tracked const fns.
    // Once that set is known, scan the parses independently. Fold only in
    // file order, with the original path and the current version's spans.
    if !files.is_empty() {
        let positions = if let Some(mut ready) = prepared {
            files.iter().map(|&(_, _, f, _)| std::mem::take(&mut ready[f])).collect()
        } else {
            // Only the crates of `files` (and what they depend on) need places.
            let mut want = vec![false; nc];
            for &(_, c, _, _) in &files { want[c] = true; }
            let places = live_places_for(prog, &want);
            interface_pass(files.len(), |j| {
                let (_, c, f, d) = files[j];
                InterfacePositions::new(&prog.files[f], d, &places[c])
            })
        };
        for ((i, c, _, d), pos) in files.into_iter().zip(positions) {
            let h = &mut per[c];
            h.str(&crate::dirs::anchored(prog.file_paths.get(i).map_or("", |p| p.as_str())));
            h.u128(d.iface);
            pos.hash(h, None);
        }
    }
    fn go(c: usize, prog: &crate::program::Program, per: &[Sip128], out: &mut Vec<u128>, done: &mut Vec<bool>, depth: u32) -> u128 {
        if done[c] || depth > 512 {
            return out[c];
        }
        let mut named: Vec<(String, u128)> = Vec::new();
        for &(_, d) in &prog.crates[c].deps {
            if d as usize == c { continue; }
            let v = go(d as usize, prog, per, out, done, depth + 1);
            named.push((prog.syms.str(prog.crates[d as usize].name).to_string(), v));
        }
        let named = crate::crate_image::canon_deps(named);
        let mut h = per[c].clone();
        h.u32(named.len() as u32);
        for v in named { h.u128(v); }
        out[c] = h.finish128();
        done[c] = true;
        out[c]
    }
    for c in 0..nc {
        go(c, prog, &per, &mut out, &mut done, 0);
    }
    out
}

/// Whether file `f` (any version of it) is one the boot's file selection skipped: loaded after the
/// boot by the post-boot loader, and not by an edit that added its module (whose files the item
/// graph has: deps.rs text_files).
pub(crate) fn outside_boot_text(prog: &crate::program::Program, f: u32) -> bool {
    let b = prog.first_version(f);
    (b as usize) >= prog.boot_files && (b as usize) < prog.files.len() && !prog.front_macro_fragments.contains(&(b as usize))
        && !prog.edit_added_files().iter().any(|x| x.0 == b)
}

/// Per crate: the text of its files the boot's file selection skipped (0: none) -- those the
/// post-boot loader loaded since, as their versions now are, and those it has still to load, as
/// on disk (a restored image holds the first kind past its boot files, a cold boot has only the
/// second: the same files). The item graph and the interfaces are of the boot's files only, so
/// the code keys take this in whole (`late_views`) and the fingerprint checks with it
/// (Cache::fp_now): a warm run of an edit of such a file never links the old text's code.
/// `memo`: the hash of each loaded file version so far.
pub(crate) fn late_texts(prog: &crate::program::Program, memo: &mut std::collections::HashMap<u32, u128>) -> Vec<u128> {
    late_texts_from(prog, memo, 0)
}

/// `late_texts` of the crates from `first` on (those before: 0, their files neither hashed nor read).
pub(crate) fn late_texts_from(prog: &crate::program::Program, memo: &mut std::collections::HashMap<u32, u128>, first: usize) -> Vec<u128> {
    let mut per: Vec<Vec<(&str, u128)>> = vec![Vec::new(); prog.crates.len()];
    let added = prog.edit_added_files();
    for f in prog.boot_files.min(prog.files.len())..prog.files.len() {
        let f32 = f as u32;
        if prog.file_crate.get(f).is_none_or(|&c| (c as usize) < first) { continue; }
        if prog.is_edit_version(f32) || prog.front_macro_fragments.contains(&f) || added.iter().any(|x| x.0 == f32) { continue; }
        let Some(&c) = prog.file_crate.get(f) else { continue };
        let Some(path) = prog.file_paths.get(f) else { continue };
        let now = prog.current_versions().get(&f32).copied().unwrap_or(f32);
        let h = *memo.entry(now).or_insert_with(|| {
            let pf = &prog.files[now as usize];
            crate::crate_image::file_hash(path, &pf.src[..(pf.src_len as usize).min(pf.src.len())])
        });
        if let Some(v) = per.get_mut(c as usize) { v.push((path.as_str(), h)); }
    }
    for (m, (path, _, _)) in &prog.skipped_files {
        let Some(md) = prog.mods.get(*m as usize).filter(|md| md.krate as usize >= first) else { continue };
        // (an unreadable file: its absence is the input, its load reports it)
        let h = crate::vfs::read(path).map_or(0, |src| crate::crate_image::file_hash(path, &src));
        if let Some(v) = per.get_mut(md.krate as usize) { v.push((path.as_str(), h)); }
    }
    per.into_iter().map(|mut v| {
        if v.is_empty() { return 0; }
        v.sort_unstable();
        v.dedup();
        let mut h = Sip128::new();
        h.str("late-text");
        for (p, x) in v { h.str(&crate::dirs::anchored(p)); h.u128(x); }
        h.finish128()
    }).collect()
}

impl crate::codedb::LateLedger {
    pub(crate) fn node_reads() -> std::collections::HashMap<u128, Vec<(u8, String, u128)>> {
        let mut nodes: std::collections::HashMap<u128, Vec<_>> = Default::default();
        for (node, kind, name, hash) in crate::sip::node_late_inputs() { nodes.entry(node).or_default().push((kind, name, hash)); }
        nodes
    }

    /// A crate with a graph node answers for that node alone: two crates can share their name.
    pub(crate) fn of(prog: &crate::program::Program, nodes: &std::collections::HashMap<u128, Vec<(u8, String, u128)>>) -> Self {
        let mut names: std::collections::HashMap<String, Vec<_>> = Default::default();
        for (krate, kind, name, hash) in crate::sip::late_inputs() { names.entry(krate).or_default().push((kind, name, hash)); }
        let reads = prog.crates.iter().map(|c| match c.node() {
            Some(node) => nodes.get(&node),
            None => names.get(prog.syms.str(c.name)),
        }.cloned().unwrap_or_default()).collect();
        let mut sources = vec![Vec::new(); prog.crates.len()];
        for f in prog.boot_files.min(prog.files.len())..prog.files.len() {
            if !outside_boot_text(prog, f as u32) { continue; }
            if let Some(v) = prog.file_crate.get(f).and_then(|&c| sources.get_mut(c as usize)) { v.push(prog.file_paths[f].clone()); }
        }
        for (&m, (path, ..)) in &prog.skipped_files {
            if let Some(v) = prog.mods.get(m as usize).and_then(|md| sources.get_mut(md.krate as usize)) { v.push(path.clone()); }
        }
        for v in &mut sources { v.sort_unstable(); v.dedup(); }
        Self { reads, sources }
    }
}

/// Per crate: the late text (`late_texts`) of it and of every crate it depends on, which its code
/// can name (0: none has any -- that crate's keys are as without it).
pub(crate) fn late_views(prog: &crate::program::Program, late: &[u128]) -> Vec<u128> {
    let nc = prog.crates.len();
    let mut out = vec![0u128; nc];
    let mut done = vec![false; nc];
    fn go(c: usize, prog: &crate::program::Program, late: &[u128], out: &mut Vec<u128>, done: &mut Vec<bool>, depth: u32) -> u128 {
        if done[c] || depth > 512 {
            return out[c];
        }
        let mut deps: Vec<u128> = prog.crates[c].deps.iter().filter(|&&(_, d)| d as usize != c).map(|&(_, d)| go(d as usize, prog, late, out, done, depth + 1)).filter(|&x| x != 0).collect();
        let own = late.get(c).copied().unwrap_or(0);
        out[c] = if own == 0 && deps.is_empty() { 0 } else {
            deps.sort_unstable();
            deps.dedup();
            let mut h = Sip128::new();
            h.str("late-view");
            h.u128(own);
            for d in deps { h.u128(d); }
            h.finish128()
        };
        done[c] = true;
        out[c]
    }
    for c in 0..nc {
        go(c, prog, late, &mut out, &mut done, 0);
    }
    out
}

/// Per crate: its view -- what its code's keys take from the crate itself besides its items
/// (deps.rs): its name, root, edition, cfg and proc-macro-ness, its dependencies by alias with
/// their views, and the interface fingerprint (`ifaces`: a proc-macro crate's is its whole
/// fingerprint -- its code makes the expansions of the crates using it) of a crate whose items are
/// not in the graph (`atomic`: sysroot and proc-macro crates). Bound crates are folded in by
/// apply_bound as for the interface fingerprints.
pub(crate) fn crate_views(prog: &crate::program::Program, ifaces: &[u128], atomic: &[bool]) -> Vec<u128> {
    let nc = prog.crates.len();
    let mut out = vec![0u128; nc];
    let mut done = vec![false; nc];
    fn go(c: usize, prog: &crate::program::Program, ifaces: &[u128], atomic: &[bool], out: &mut Vec<u128>, done: &mut Vec<bool>, depth: u32) -> u128 {
        if done[c] || depth > 512 {
            return out[c];
        }
        let ci = &prog.crates[c];
        let mut h = crate::crate_image::fingerprint_head(prog.syms.str(ci.name), ci.root_path(), ci.edition, ci.proc_macro, &ci.cfg.set);
        h.str("view");
        if atomic.get(c).copied().unwrap_or(true) {
            h.u128(ifaces.get(c).copied().unwrap_or(0));
        }
        let mut named: Vec<(String, u128)> = Vec::new();
        for &(alias, d) in &ci.deps {
            if d as usize == c { continue; }
            let v = go(d as usize, prog, ifaces, atomic, out, done, depth + 1);
            named.push((format!("{}={}", prog.syms.str(alias), prog.syms.str(prog.crates[d as usize].name)), v));
        }
        named.sort();
        named.dedup();
        h.u32(named.len() as u32);
        for (n, v) in named { h.str(&n); h.u128(v); }
        out[c] = h.finish128();
        done[c] = true;
        out[c]
    }
    for c in 0..nc {
        go(c, prog, ifaces, atomic, &mut out, &mut done, 0);
    }
    out
}

/// The interface fingerprints `plain` (bound-set free: what a collected image stores) with the
/// loader's bound crates folded in. `bound` = (crate index, binding identity: provided.rs
/// binding_identity) of the provided crates this program binds instead of compiling. The binding
/// identity, not the crate's source identity: its source text is in the fingerprints and body
/// keys like any crate's, so an edit of a bound crate's fn bodies (a HAL fix) keeps the code above it.
///
/// Whether a crate is bound changes the code of whatever can reach it (bridge calls instead of
/// compiled callees), and so does which types cross the boundary: that set is global to the
/// bound crates (`provided_shared_contains` walks every bound fn's signature, which reaches types
/// of other bound crates; lower.rs check_provided_*). A bound crate's fn signature can only name
/// the types of crates it depends on, so the types of P are affected by P and by the bound crates
/// that depend on P. The view of a crate c is therefore: the bound crates reachable from c
/// (through its dependencies, itself included) plus the bound crates depending on any of those,
/// each by (name, binding identity). A crate with an empty view (std, anything that cannot reach a
/// bound crate) keeps its plain fingerprint and shares with every program.
pub(crate) fn apply_bound(prog: &crate::program::Program, plain: &[u128], bound: &[(u32, u64)]) -> Vec<u128> {
    let n = plain.len();
    if bound.is_empty() { return plain.to_vec(); }
    // bound crates sorted by name: bit k of a mask = sorted[k]
    let mut sorted: Vec<(String, u64, u32)> = bound.iter().filter(|(k, _)| (*k as usize) < n)
        .map(|(k, src)| (prog.syms.str(prog.crates[*k as usize].name).to_string(), *src, *k)).collect();
    sorted.sort();
    sorted.dedup_by(|a, b| a.2 == b.2);
    assert!(sorted.len() <= 128, "more than 128 bound crates");
    let mut reach = vec![0u128; n];
    for (bit, (_, _, k)) in sorted.iter().enumerate() { reach[*k as usize] |= 1u128 << bit; }
    loop {
        let mut changed = false;
        for c in 0..n {
            let mut m = reach[c];
            for &(_, d) in &prog.crates[c].deps {
                if (d as usize) < n && d as usize != c { m |= reach[d as usize]; }
            }
            if m != reach[c] { reach[c] = m; changed = true; }
        }
        if !changed { break; }
    }
    // dependents[P] = bound crates Q that reach P
    let mut dependents = vec![0u128; sorted.len()];
    for (qbit, (_, _, q)) in sorted.iter().enumerate() {
        for (p, dep) in dependents.iter_mut().enumerate() {
            if reach[*q as usize] >> p & 1 == 1 { *dep |= 1u128 << qbit; }
        }
    }
    (0..n).map(|c| {
        let mut view = reach[c];
        for p in 0..sorted.len() { if reach[c] >> p & 1 == 1 { view |= dependents[p]; } }
        if view == 0 { return plain[c]; }
        let mut h = Sip128::new();
        h.str("iface-bound");
        h.u128(plain[c]);
        for (bit, (name, src, _)) in sorted.iter().enumerate() {
            if view >> bit & 1 == 1 { h.str(name); h.u64(*src); }
        }
        h.finish128()
    }).collect()
}

/// The digests of files `want` into `out` (indexed by file), on several threads.
pub(crate) fn file_digests_of(prog: &crate::program::Program, want: &[usize], out: &mut [Option<std::sync::Arc<FileDigest>>]) {
    digest_files(&prog.files, want.len(), |i| want[i], &AtomicBool::new(false), out)
}

/// Every file's digest, on several threads (the cache's open).
pub(crate) fn file_digests(prog: &crate::program::Program) -> Vec<Option<std::sync::Arc<FileDigest>>> {
    all_digests(&prog.files, &AtomicBool::new(false))
}

fn all_digests(files: &[Arc<ParsedFile>], stop: &AtomicBool) -> Vec<Option<Arc<FileDigest>>> {
    let mut out = vec![None; files.len()];
    digest_files(files, out.len(), |i| i, stop, &mut out);
    out
}

fn digest_files(files: &[Arc<ParsedFile>], n: usize, index: impl Fn(usize) -> usize + Sync, stop: &AtomicBool, out: &mut [Option<Arc<FileDigest>>]) {
    if n == 0 { return; }
    scan(n, crate::unit_cache::frontend_workers().min(n), stop, |i| {
        let f = index(i);
        Some((f, Arc::new(file_digest(files.get(f)?))))
    }, |(_, entry)| {
        if let Some((f, d)) = entry {
            if let Some(slot) = out.get_mut(f) { *slot = Some(d); }
        }
    });
}

/// Keep the caller in the pass. A large crate or file may dominate a
/// static partition, so workers take the next free index as they finish.
fn interface_pass<T: Default + Send>(n: usize, read: impl Fn(usize) -> T + Sync) -> Vec<T> {
    interface_pass_until(n, &AtomicBool::new(false), read)
}

pub(super) fn interface_pass_until<T: Default + Send>(n: usize, stop: &AtomicBool, read: impl Fn(usize) -> T + Sync) -> Vec<T> {
    let mut out: Vec<_> = std::iter::repeat_with(T::default).take(n).collect();
    scan(n, super::pass_threads(n), stop, read, |(i, value)| out[i] = value);
    out
}

fn scan<T: Send>(n: usize, workers: usize, stop: &AtomicBool, read: impl Fn(usize) -> T + Sync, mut put: impl FnMut((usize, T))) {
    let next = AtomicUsize::new(0);
    let take = || std::iter::from_fn(|| {
        if stop.load(Ordering::Relaxed) { return None; }
        let i = next.fetch_add(1, Ordering::Relaxed);
        (i < n).then(|| (i, read(i)))
    });
    if workers == 1 { return take().for_each(put); }
    crate::pool::scope(|s| {
        let hs: Vec<_> = (1..workers).map(|_| s.spawn(|| take().collect::<Vec<_>>())).collect();
        take().for_each(&mut put);
        for h in hs { h.join().unwrap().into_iter().for_each(&mut put); }
    });
}

/// The inputs to caller-location analysis outside the immutable parses.
/// Sysroot crates have no outgoing edges in this analysis.
#[derive(PartialEq)]
struct PlaceInput {
    files: Vec<usize>,
    deps: Option<Vec<(crate::program::Sym, u32)>>,
    const_trait_impl: bool,
}

fn place_inputs(prog: &crate::program::Program, preview: bool) -> Option<Vec<PlaceInput>> {
    // A live edit can map a boot file's digest to another version's spans.
    // Leave those to the live path, including any discarded edit versions.
    if !prog.current_versions().is_empty() || (0..prog.files.len()).any(|i| !prog.is_current_version(i as u32)) {
        return None;
    }
    Some(crate::check_reuse::files_by_crate(prog).into_iter().enumerate().map(|(c, files)| {
        let sysroot = sysroot_crate(prog, c);
        PlaceInput { files, deps: (!sysroot).then(|| prog.crates[c].deps.clone()), const_trait_impl: const_trait_impl(prog, c, sysroot, preview) }
    }).collect())
}

fn scan_positions(inputs: &[PlaceInput], files: &[Arc<ParsedFile>], digests: &[Option<Arc<FileDigest>>], stop: &AtomicBool) -> (Vec<CrateFacts>, Vec<InterfacePositions>) {
    let facts = interface_pass_until(inputs.len(), stop, |c| {
        let input = &inputs[c];
        CrateFacts::read_files(files, &input.files, input.deps.is_none(), input.const_trait_impl, false)
    });
    if stop.load(Ordering::Relaxed) { return (Vec::new(), Vec::new()); }
    let places = resolve_places(&facts, |c| inputs[c].deps.as_deref());
    let rows: Vec<_> = inputs.iter().enumerate().flat_map(|(c, input)| input.files.iter().map(move |&f| (f, c))).collect();
    let mut positions: Vec<_> = std::iter::repeat_with(InterfacePositions::default).take(files.len()).collect();
    scan(rows.len(), super::pass_threads(rows.len()), stop, |i| {
        let (f, c) = rows[i];
        InterfacePositions::new(&files[f], digests[f].as_ref().unwrap(), &places[c])
    }, |(i, value)| positions[rows[i].0] = value);
    (facts, positions)
}

struct ScannedFiles {
    files: Vec<Arc<ParsedFile>>,
    digests: Vec<Option<Arc<FileDigest>>>,
    positions: Option<(Vec<PlaceInput>, Vec<CrateFacts>, Vec<InterfacePositions>)>,
}

/// Digest completed parses beside import resolution and scan their caller
/// locations during declaration collection. The final fold stays at open.
pub(crate) struct PendingDigests {
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<ScannedFiles>>,
}

impl PendingDigests {
    pub(crate) fn start(prog: &crate::program::Program) -> Option<Self> {
        let files = prog.files.clone();
        let inputs = place_inputs(prog, true);
        let stop = Arc::new(AtomicBool::new(false));
        let cancelled = stop.clone();
        let worker = crate::run_threads::spawn("run-interface", move || {
            let _z = crate::zone_alloc::compiler_thread();
            let _mem = crate::memstat::tag(crate::memstat::Tag::CacheLoad);
            let began = std::time::Instant::now();
            let digests = all_digests(&files, &cancelled);
            let scanned = began.elapsed();
            let positions = inputs.filter(|_| !cancelled.load(Ordering::Relaxed)).map(|inputs| {
                let (facts, positions) = scan_positions(&inputs, &files, &digests, &cancelled);
                (inputs, facts, positions)
            });
            if crate::preload::trace() {
                eprintln!("boot-trace: interface digests {} files {:.1} ms, positions {:.1} ms", files.len(),
                    scanned.as_secs_f64() * 1e3, (began.elapsed() - scanned).as_secs_f64() * 1e3);
            }
            ScannedFiles { files, digests, positions }
        }).ok()?;
        Some(Self { stop, worker: Some(worker) })
    }

    pub(super) fn finish(mut self, prog: &crate::program::Program) -> (Vec<Option<Arc<FileDigest>>>, Option<Vec<InterfacePositions>>) {
        let began = std::time::Instant::now();
        let ScannedFiles { files, mut digests, positions } = self.worker.take().unwrap().join().unwrap_or_else(|e| std::panic::resume_unwind(e));
        let waited = began.elapsed();
        // Declaration collection can load further modules. Keep a slot only
        // if it still names the very same immutable parse.
        digests.resize(prog.files.len(), None);
        let want: Vec<_> = prog.files.iter().enumerate().filter_map(|(i, pf)| {
            (!files.get(i).is_some_and(|old| Arc::ptr_eq(old, pf))).then_some(i)
        }).collect();
        file_digests_of(prog, &want, &mut digests);
        // A single changed input can make another crate's const fn observe
        // its caller. Only the complete, unchanged graph can reuse positions.
        let positions = positions.and_then(|(inputs, facts, positions)| {
            let reuse = want.is_empty() && files.len() == prog.files.len() && place_inputs(prog, false).as_ref() == Some(&inputs);
            if reuse && facts.len() == prog.crates.len() {
                let by_crate = crate::check_reuse::files_by_crate(prog);
                if let Some(fact_inputs) = crate_facts_inputs(prog, &by_crate) {
                    let mut saved = prog.boot_crate_facts.lock().unwrap();
                    if saved.len() < prog.crates.len() { saved.resize(prog.crates.len(), (0, Vec::new())); }
                    for (c, f) in facts.into_iter().enumerate() {
                        if let Some(k) = fact_inputs[c] {
                            if saved[c].0 != k || saved[c].1.is_empty() {
                                saved[c] = (k, f.encode());
                            }
                        }
                    }
                }
            }
            reuse.then_some(positions)
        });
        if crate::preload::trace() {
            eprintln!("boot-trace: interface digest wait {:.1} ms, {} added or replaced, {:.1} ms exposed, positions reused {}",
                waited.as_secs_f64() * 1e3, want.len(), began.elapsed().as_secs_f64() * 1e3, positions.is_some());
        }
        (digests, positions)
    }
}

impl Drop for PendingDigests {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            // An abandoned load only waits for files already in progress.
            self.stop.store(true, Ordering::Relaxed);
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::program::{DefId, DefKind};

    #[test]
    fn parallel_check_digests_match_serial_by_file() {
        let session = std::sync::Arc::new(crate::Session::default());
        let mut prog = crate::program::Program::new(&session);
        for i in 0..17 {
            let src = format!("{}fn f{i}() -> u32 {{ {i} }}", "\n".repeat(i));
            let pf = crate::parser::parse_owned(&session, src.into_bytes(), 2021).unwrap();
            prog.files.push(std::sync::Arc::new(pf));
        }
        let all = super::file_digests(&prog);
        let want = [16, 3, 7, 0, 3];
        let places = super::CratePlaces { coarse: true, ..Default::default() };
        let positions = |f: usize| super::InterfacePositions::new(&prog.files[f], all[f].as_ref().unwrap(), &places);
        let ordered = super::interface_pass(want.len(), |i| positions(want[i]));
        let mut serial_positions = crate::sip::Sip128::new();
        let mut parallel_positions = crate::sip::Sip128::new();
        for (f, position) in want.into_iter().zip(ordered) {
            positions(f).hash(&mut serial_positions, None);
            position.hash(&mut parallel_positions, None);
        }
        assert_eq!(serial_positions.finish128(), parallel_positions.finish128());
        let mut some = vec![None; prog.files.len()];
        super::file_digests_of(&prog, &want, &mut some);
        for (i, pf) in prog.files.iter().enumerate() {
            let serial = super::file_digest(pf).encode(0);
            assert_eq!(all[i].as_ref().unwrap().encode(0), serial);
            assert_eq!(some[i].as_ref().map(|d| d.encode(0)), want.contains(&i).then_some(serial));
        }
    }

    #[test]
    fn pending_digests_follow_the_parses_at_open() {
        use std::sync::Arc;
        let session = Arc::new(crate::Session::default());
        let mut prog = crate::program::Program::new(&session);
        let parse = |src: &str| Arc::new(crate::parser::parse_owned(&session, src.as_bytes().to_vec(), 2021).unwrap());
        prog.files.push(parse("fn f() { struct Inner; let _ = Inner; }"));
        prog.files.push(parse("pub const VALUE: u8 = 1;"));
        let pending = super::PendingDigests::start(&prog).unwrap();
        let old = super::file_digest(&prog.files[1]).iface;
        prog.files[1] = parse("pub const VALUE: u8 = 2;");
        prog.files.push(parse("fn new_module() -> u8 { VALUE }"));
        let (digests, positions) = pending.finish(&prog);
        assert!(positions.is_none());
        assert_ne!(digests[1].as_ref().unwrap().iface, old);
        assert_eq!(digests.len(), prog.files.len());
        for (pf, d) in prog.files.iter().zip(digests) {
            assert_eq!(d.unwrap().encode(0), super::file_digest(pf).encode(0));
        }
        let abandoned = super::PendingDigests::start(&prog).unwrap();
        drop(abandoned);
        assert!(prog.files.iter().all(|pf| Arc::strong_count(pf) == 1));
    }

    fn function_keys(src: &str) -> (u128, u128, Option<u128>) {
        let session = std::sync::Arc::new(crate::Session::default());
        let pf = crate::parser::parse_owned(&session, src.as_bytes().to_vec(), 2021).unwrap();
        let d = super::file_digest(&pf);
        let item = pf.ast.root_items[0];
        let places = super::CratePlaces { coarse: false, names: vec!["alias".into()] };
        (d.iface, super::body_hash(&pf, &d, item).unwrap(), super::pos_digest(&pf, &d, item, Some(&places)))
    }

    #[test]
    fn semantic_item_keys_ignore_trivia_and_preserve_token_contents() {
        let before = function_keys("fn f(){struct S; let _ = (S, \"caller line!()\");}");
        let after = function_keys("// moved\n\nfn /* alias() */ f () {\n  struct S ; // line!()\n\n  let _ /* nested /* x */ */ = (S,\"caller line!()\");\n}");
        assert_eq!(before.2, None);
        assert_eq!(before, after);
        let body = |s: &str| function_keys(&format!("fn f() {{ {s} }}")).1;
        assert_eq!(body("let x = 1;"), body("let/**/x = 1;"));
        for (a, b) in [
            ("\"a b\"", "\"a  b\""), ("b\"a b\"", "b\"a  b\""), ("r#\"a b\"#", "r#\"a  b\"#"),
            ("' '", "'x'"), ("b' '", "b'x'"), ("__relax_1", "__relax_2"), ("a && b", "a & &b"),
            ("stringify!(a+b)", "stringify!(a + b)"),
            ("/// first\nstruct S;", "/// second\nstruct S;"),
        ] {
            assert_ne!(body(a), body(b), "{a} and {b}");
        }
        assert_ne!(function_keys("#[doc = \"a b\"] fn f(){}").0, function_keys("#[doc = \"a  b\"] fn f(){}").0);
    }

    #[test]
    fn compile_time_locations_track_edits_above_and_within_the_item() {
        for call in ["line!()", "column /* gap */ !()", "file!()", "const { alias() }",
            "const { core::panic::Location::caller() }", "[0; alias()]", "f::<{ alias() }>()"] {
            let key = |before: &str, inside: &str| function_keys(&format!("{before}fn f() {{ {inside}{call} }}")).2.unwrap();
            let old = key("", "");
            assert_ne!(old, key("\n", ""), "{call}");
            assert_ne!(old, key("", "\n    "), "{call}");
        }
        assert_eq!(function_keys("fn f() { core::panic::Location::caller() }").2, None);
        assert_eq!(function_keys("fn f() { alias() }").2, None);
    }

    #[test]
    fn folded_location_inputs_follow_the_constant_in_the_item_graph() {
        let keys = |source: &str| {
            let session = std::sync::Arc::new(crate::Session::default());
            let pf = crate::parser::parse_owned(&session, source.as_bytes().to_vec(), 2021).unwrap();
            let d = super::file_digest(&pf);
            let places = super::CratePlaces { coarse: false, names: vec!["alias".into()] };
            let positions = super::InterfacePositions::new(&pf, &d, &places);
            let key = |i: usize| {
                let it = pf.ast.item(pf.ast.root_items[i]);
                let mut h = crate::sip::Sip128::new();
                positions.hash(&mut h, Some(&[(it.lo, it.hi)]));
                h.finish128()
            };
            (d.iface, key(0), key(1))
        };
        let src = "const AT: u32 = alias();\nconst OTHER: u32 = 1;";
        let old = keys(src);
        let new = keys(&src.replace("= alias", "=\n  alias"));
        assert_eq!(old.0, new.0);
        assert_ne!(old.1, new.1);
        assert_eq!(old.2, new.2);
    }

    /// Identities (stable::def_ident: TypeId, cache definition keys) of a fixture's impls and
    /// their items, by def path.
    fn idents(root: &std::path::Path, src: &str) -> Vec<(String, u128)> {
        let sess = &std::sync::Arc::new(crate::Session::default());
        let source = root.join("fixture.rs");
        std::fs::write(&source, src).unwrap();
        let mut prog = crate::program::Program::new(sess);
        prog.load_crate("fixture", source.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(sess, &[]), Vec::new()).unwrap();
        prog.resolve_imports();
        let mut out = Vec::new();
        for i in 0..prog.defs.len() {
            let d = DefId(i as u32);
            let def = prog.def(d);
            if prog.crates[def.krate as usize].root_mod as usize >= prog.mods.len() { continue; }
            if !matches!(def.kind, DefKind::Impl | DefKind::AssocFn) || prog.syms.str(prog.crates[def.krate as usize].name) != "fixture" { continue; }
            let mut h = crate::sip::Sip128::new();
            crate::stable::def_ident(&prog, d, &mut h);
            let name = if def.kind == DefKind::Impl { format!("impl#{}", i) } else { prog.def_path(d) };
            out.push((name, h.finish128()));
        }
        std::fs::remove_file(&source).unwrap();
        out
    }

    /// A fixture crate's one file: its check extra with its crate's places, those places, and
    /// whether a `caller` token is in what its macros expanded to.
    fn extra_of(src: &str) -> (u128, crate::check_reuse::CratePlaces, bool) {
        let root = std::env::temp_dir().join(format!("relax-check-extra-{}-{}", std::process::id(), crate::clock::wall_ns()));
        std::fs::create_dir_all(&root).unwrap();
        let sess = &std::sync::Arc::new(crate::Session::default());
        let source = root.join("fixture.rs");
        std::fs::write(&source, src).unwrap();
        // (with the sysroot: its macros are what `assert!` and `debug_assert!` name)
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        let mut prog = crate::program::Program::new(sess);
        let (core, std_deps) = crate::load_std_crates(sess, &mut prog).unwrap();
        let c = prog.load_crate_deferred("fixture", source.to_str().unwrap(), 2021, crate::program_cfg(sess, &[]), std_deps).unwrap();
        prog.prelude_crate = Some(core);
        prog.resolve_imports();
        std::fs::remove_dir_all(&root).unwrap();
        let places = super::live_places(&prog).swap_remove(c as usize);
        let f = prog.file_crate.iter().position(|&k| k == c).unwrap();
        let pf = &prog.files[f];
        let expanded = (0..pf.toks.len()).any(|i| { let t = pf.toks.at(i); t.lo >= pf.src_len && super::ident_name(pf, t) == Some("caller") });
        (super::check_extra(pf, &places), places, expanded)
    }

    /// The `caller` a built-in panic expands to reads no position: a file whose constants only
    /// assert, and a `#[track_caller] const fn` that only asserts, have no check extra, and the fn
    /// is no name that reads one. A `caller` written as an assertion's argument, and one a
    /// `macro_rules!` named like the built-in expands to, are read.
    #[test]
    fn fmtmac_panic_caller_exempt_but_authored_and_shadowed_caller_not_exempt() {
        let (extra, places, expanded) = extra_of("const _: () = assert!(1 == 1);\n");
        assert!(expanded, "the assertion expands to a panic with its caller");
        assert_eq!((extra, places), (0, Default::default()), "a constant that only asserts");
        let (extra, places, expanded) = extra_of("#[track_caller]\npub const fn assume(c: bool) { debug_assert!(c); }\nconst _: () = assume(true);\n");
        assert!(expanded, "the tracked fn's body is parsed, its assertion expanded");
        assert_eq!((extra, places), (0, Default::default()), "a tracked const fn that only asserts");
        let (extra, places, _) = extra_of("const _: () = assert!(core::panic::Location::caller().line() > 0);\n");
        assert!(extra != 0 && places == Default::default(), "a caller written in an assertion's condition");
        let (extra, places, expanded) = extra_of("macro_rules! assert { () => { core::panic::Location::caller().line() }; }\nconst N: u32 = assert!();\n");
        assert!(expanded, "the shadowing macro's expansion holds the caller");
        assert!(extra != 0 && places == Default::default(), "a macro_rules! named as the built-in");
        let (extra, places, _) = extra_of("#[track_caller]\nconst fn here() -> u32 { core::panic::Location::caller().line() }\nuse here as there;\nconst N: u32 = there();\n");
        assert!(extra != 0 && places.names.iter().map(|n| n.as_ref()).eq(["here", "there"]), "a tracked const fn that reads its caller, and its alias: {places:?}");
        let (extra, places, expanded) = extra_of("#[track_caller]\npub const fn check_pos(x: u32) { debug_assert!(x > 0, \"bad {}\", x); }\nconst fn f(x: u32) { assert!(x > 0, \"bad {}\", x); }\nconst _: () = { check_pos(1); f(1); };\n");
        assert!(expanded, "formatted assert/debug_assert expands with T::Interp");
        assert_eq!((extra, places), (0, Default::default()), "formatted assert/debug_assert with T::Interp arg");
    }

    /// Impls with identical headers (two `impl Twin` blocks, a macro's impls) get different
    /// identities, and the identities do not move when text above them changes.
    #[test]
    fn identical_impl_headers_are_told_apart_and_position_free() {
        let body = "pub struct Twin;\nimpl Twin { pub fn a(&self) -> u32 { 1 } }\nimpl Twin { pub fn b(&self) -> u32 { 2 } }\nmacro_rules! twin { ($n:ident) => { impl Twin { pub fn $n(&self) -> u32 { 3 } } } }\ntwin!(c);\ntwin!(d);\n";
        // one path for both versions (the crate's identity is its name and root file)
        let root = std::env::temp_dir().join(format!("relax-impl-twins-{}-{}", std::process::id(), crate::clock::wall_ns()));
        std::fs::create_dir_all(&root).unwrap();
        let a = idents(&root, body);
        let impls: Vec<u128> = a.iter().filter(|x| x.0.starts_with("impl#")).map(|x| x.1).collect();
        assert_eq!(impls.len(), 4, "{:?}", a);
        let mut uniq = impls.clone();
        uniq.sort();
        uniq.dedup();
        assert_eq!(uniq.len(), 4, "identical impl headers share an identity: {:?}", a);
        let mut fns: Vec<u128> = a.iter().filter(|x| !x.0.starts_with("impl#")).map(|x| x.1).collect();
        fns.sort();
        fns.dedup();
        assert_eq!(fns.len(), 4, "{:?}", a);
        // text above every item: same identities
        let b = idents(&root, &format!("// a comment that moves everything below it\n\n{}", body));
        std::fs::remove_dir(&root).unwrap();
        let ids = |v: &[(String, u128)]| { let mut x: Vec<u128> = v.iter().map(|x| x.1).collect(); x.sort(); x };
        assert_eq!(ids(&a), ids(&b));
    }
}
