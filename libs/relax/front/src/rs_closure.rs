//! The item-level closure: names demanded so far schedule the files and items they can affect,
//! the scheduled source ranges are evaluated for their references on workers, and the new names
//! start the next round, until nothing new is found.

use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Strength { Declared, Used }

/// A set of symbols as a bitmap (a symbol is a dense id).
#[derive(Default)]
struct Bits(Vec<u64>);
impl Bits {
    fn insert(&mut self, s: Sym) -> bool {
        let (word, bit) = (s as usize / 64, s % 64);
        if word >= self.0.len() { self.0.resize(word + 1, 0); }
        let new = self.0[word] >> bit & 1 == 0;
        self.0[word] |= 1 << bit;
        new
    }
    fn contains(&self, s: Sym) -> bool {
        self.0.get(s as usize / 64).is_some_and(|w| w >> (s % 64) & 1 != 0)
    }
}

/// A crate's boundary names while its closure runs: each evaluation's references are folded in as they
/// are produced (a name repeats across thousands of evaluations; the sets keep it once).
#[derive(Default)]
struct Accumulated { declared: HashSet<Sym>, used: HashSet<Sym>, members: HashSet<Sym> }

/// What an evaluation's own names are removed from its references: nothing, one module, or an item's names.
#[derive(Clone, Copy)]
enum Exclude { Module(Sym), Names(Span) }

struct Work<'a> { file: usize, module: &'a str, module_sym: Sym, ranges: Vec<(usize, usize)>, strength: Strength, exclude: Exclude }

/// A run of `Syms::flat`.
#[derive(Clone, Copy, Default)]
struct Span(u32, u32);

/// The symbols of one item's strings.
#[derive(Clone, Copy, Default)]
struct ItemSyms { module: Sym, names: Span, selves: Span, traits: Span, dyns: Span, members: Span }

struct Syms { flat: Vec<Sym> }
impl Syms {
    fn get(&self, span: Span) -> &[Sym] { &self.flat[span.0 as usize..(span.0 + span.1) as usize] }
}

fn insert_sorted(set: &mut Vec<Sym>, s: Sym) {
    if let Err(at) = set.binary_search(&s) { set.insert(at, s); }
}

/// The items to look at, smallest (file, item) first, each queued once at a time.
struct ItemQueue { heap: std::collections::BinaryHeap<std::cmp::Reverse<(usize, usize)>>, queued: Vec<Vec<bool>> }
impl ItemQueue {
    fn new(parsed: &[Arc<Vec<Item>>]) -> Self {
        Self { heap: Default::default(), queued: parsed.iter().map(|items| vec![false; items.len()]).collect() }
    }
    fn insert(&mut self, (f, i): (usize, usize)) {
        if !std::mem::replace(&mut self.queued[f][i], true) { self.heap.push(std::cmp::Reverse((f, i))); }
    }
    fn pop(&mut self) -> Option<(usize, usize)> {
        let std::cmp::Reverse((f, i)) = self.heap.pop()?;
        self.queued[f][i] = false;
        Some((f, i))
    }
    fn is_empty(&self) -> bool { self.heap.is_empty() }
}

/// The files to reach in the next round, each with the first (cause, key) that asked for it.
struct ReachQueue { files: Vec<(usize, (String, String))>, queued: Vec<bool> }
impl ReachQueue {
    fn add(&mut self, f: usize, why: impl FnOnce() -> (String, String)) {
        if !std::mem::replace(&mut self.queued[f], true) { self.files.push((f, why())); }
    }
    /// The queued files in file order; the queue is empty again.
    fn take(&mut self) -> Vec<(usize, (String, String))> {
        let mut files = std::mem::take(&mut self.files);
        files.sort_unstable_by_key(|file| file.0);
        for &(f, _) in &files { self.queued[f] = false; }
        files
    }
    fn is_empty(&self) -> bool { self.files.is_empty() }
}

/// The symbols of the closure's strings.
struct Symbols { syms: Syms, file_module: Vec<Sym>, items: Vec<Vec<ItemSyms>> }

enum FrozenIndex<P> {
    Empty,
    Dense { base: Sym, offsets: Vec<u32>, data: Vec<P> },
    Sparse { ranges: HashMap<Sym, (u32, u32)>, data: Vec<P> },
    Wide(HashMap<Sym, Vec<P>>),
}

impl<P> Default for FrozenIndex<P> {
    fn default() -> Self { Self::Empty }
}

impl<P: Copy + Ord> FrozenIndex<P> {
    /// Sorts & deduplicates `(sym, posting)` pairs and freezes into a single flat `data` array.
    /// Dense direct-indexed `offsets` when `span <= max(4 * distinct_keys, 256)`, else sparse `ranges`.
    fn from_pairs(mut pairs: Vec<(Sym, P)>) -> Self {
        if pairs.is_empty() { return Self::Empty; }
        pairs.sort_unstable();
        pairs.dedup();
        if pairs.len() > u32::MAX as usize {
            let mut map: HashMap<Sym, Vec<P>> = HashMap::default();
            for (sym, val) in pairs { map.entry(sym).or_default().push(val); }
            return Self::Wide(map);
        }
        let min_sym = pairs[0].0;
        let max_sym = pairs[pairs.len() - 1].0;
        let mut distinct = 1u64;
        for w in pairs.windows(2) {
            if w[0].0 != w[1].0 { distinct += 1; }
        }
        let span = (max_sym as u64 - min_sym as u64) + 1;
        let dense_ok = span <= distinct.saturating_mul(4).max(256)
            && usize::try_from(span).ok().and_then(|s| s.checked_add(1)).is_some();
        if dense_ok {
            let span_usize = span as usize;
            let mut offsets = vec![0u32; span_usize + 1];
            let mut data = Vec::with_capacity(pairs.len());
            // `pairs` is already sorted by `sym`, so pushing `val` writes `data` in final CSR order.
            for (sym, val) in pairs {
                offsets[(sym - min_sym) as usize + 1] += 1;
                data.push(val);
            }
            for i in 1..=span_usize { offsets[i] += offsets[i - 1]; }
            debug_assert_eq!(offsets[span_usize] as usize, data.len());
            Self::Dense { base: min_sym, offsets, data }
        } else {
            let mut ranges = HashMap::default();
            ranges.reserve(distinct as usize);
            let mut data = Vec::with_capacity(pairs.len());
            let mut i = 0;
            while i < pairs.len() {
                let sym = pairs[i].0;
                let start = data.len() as u32;
                while i < pairs.len() && pairs[i].0 == sym {
                    data.push(pairs[i].1);
                    i += 1;
                }
                ranges.insert(sym, (start, data.len() as u32 - start));
            }
            Self::Sparse { ranges, data }
        }
    }

    #[inline]
    fn get(&self, sym: Sym) -> &[P] {
        match self {
            Self::Empty => &[],
            Self::Dense { base, offsets, data } => {
                let Some(idx) = sym.checked_sub(*base) else { return &[]; };
                let idx = idx as usize;
                if idx >= offsets.len() - 1 { return &[]; }
                &data[offsets[idx] as usize..offsets[idx + 1] as usize]
            }
            Self::Sparse { ranges, data } => match ranges.get(&sym) {
                Some(&(start, len)) => &data[start as usize..start as usize + len as usize],
                None => &[],
            },
            Self::Wide(map) => map.get(&sym).map_or(&[], Vec::as_slice),
        }
    }
}

enum FilePostings {
    Compact(FrozenIndex<u32>),
    Wide(FrozenIndex<usize>),
}
impl Default for FilePostings {
    fn default() -> Self { Self::Compact(FrozenIndex::Empty) }
}
impl FilePostings {
    #[inline]
    fn for_each(&self, sym: Sym, mut f: impl FnMut(usize)) {
        match self {
            Self::Compact(idx) => for &v in idx.get(sym) { f(v as usize); },
            Self::Wide(idx) => for &v in idx.get(sym) { f(v); },
        }
    }
}

enum ItemPostings {
    Compact(FrozenIndex<(u32, u32)>),
    Wide(FrozenIndex<(usize, usize)>),
}
impl Default for ItemPostings {
    fn default() -> Self { Self::Compact(FrozenIndex::Empty) }
}
impl ItemPostings {
    #[inline]
    fn for_each(&self, sym: Sym, mut f: impl FnMut((usize, usize))) {
        match self {
            Self::Compact(idx) => for &(a, b) in idx.get(sym) { f((a as usize, b as usize)); },
            Self::Wide(idx) => for &v in idx.get(sym) { f(v); },
        }
    }
}

/// Reverse dependency indexes: a new name schedules only the files and items it can affect,
/// including impl conjunctions and dynamic dispatch markers.
#[derive(Default)]
struct Index {
    trait_members: HashMap<Sym, Vec<Sym>>,
    declarations: FilePostings,
    impl_files: FilePostings,
    modules: FilePostings,
    users: ItemPostings,
    member_users: ItemPostings,
}

/// What every round reads.
struct ReachCx<'p, 'a: 'p> {
    files: &'p [FileInput<'a>],
    parsed: &'p [Arc<Vec<Item>>],
    symbols: Symbols,
    index: Index,
    /// the std traits' names: their impls' members are all called
    implicit: Bits,
    profile: bool,
    /// RELAX_ITEMS_TRACE
    trace: bool,
}

/// RELAX_ITEMS_TRACE only: why things were selected.
struct Trace {
    on: bool,
    causes: HashMap<String, usize>,
    /// name/member -> first file whose reference produced it
    origin: HashMap<String, usize>,
    member_origin: HashMap<String, usize>,
    /// per file: the name or member that reached it
    trigger: Vec<Option<String>>,
}

/// What the rounds change.
struct State {
    used: Bits,
    declared: Bits,
    members: Bits,
    reached: Vec<bool>,
    reasons: Vec<(String, String)>,
    item_used: Vec<Vec<bool>>,
    /// a member's flag sits at its item's offset plus its index, one vector per file
    member_start: Vec<Vec<u32>>,
    member_used: Vec<Vec<bool>>,
    queue: ItemQueue,
    reach_queue: ReachQueue,
    /// names and members the next round starts from
    pending: Vec<(Strength, Sym)>,
    pending_members: Vec<Sym>,
    visits: usize,
    trace: Trace,
}

impl State {
    fn new(parsed: &[Arc<Vec<Item>>], trace: bool) -> Self {
        let n = parsed.len();
        Self {
            used: Bits::default(), declared: Bits::default(), members: Bits::default(),
            reached: vec![false; n],
            reasons: vec![(String::new(), String::new()); n],
            item_used: parsed.iter().map(|items| vec![false; items.len()]).collect(),
            member_start: parsed.iter().map(|items| { let mut at = 0u32; items.iter().map(|i| { let s = at; at += i.members.len() as u32; s }).collect() }).collect(),
            member_used: parsed.iter().map(|items| vec![false; items.iter().map(|i| i.members.len()).sum()]).collect(),
            queue: ItemQueue::new(parsed),
            reach_queue: ReachQueue { files: Vec::new(), queued: vec![false; n] },
            pending: Vec::new(), pending_members: Vec::new(), visits: 0,
            trace: Trace { on: trace, causes: Default::default(), origin: Default::default(), member_origin: Default::default(), trigger: vec![None; n] },
        }
    }
}

/// Every string the closure compares as a symbol: a name is one `u32`, equal names equal symbols.
#[inline(never)]
fn intern(names: &demand::Names, cache: &mut demand::SymCache, files: &[FileInput<'_>], parsed: &[Arc<Vec<Item>>]) -> Symbols {
    let mut syms = Syms { flat: Vec::new() };
    let file_module: Vec<Sym> = files.iter().map(|f| names.sym(cache, f.module)).collect();
    let mut item_syms: Vec<Vec<ItemSyms>> = Vec::with_capacity(files.len());
    for items in parsed.iter() {
        let mut list = Vec::with_capacity(items.len());
        let mut last: Option<(&str, Sym)> = None;
        for item in items.iter() {
            let module = match last { Some((m, s)) if m == item.module => s, _ => { let s = names.sym(cache, &item.module); last = Some((&item.module, s)); s } };
            let span = |flat: &mut Vec<Sym>, it: &mut dyn Iterator<Item = Sym>| { let a = flat.len(); flat.extend(it); Span(a as u32, (flat.len() - a) as u32) };
            let names_span = span(&mut syms.flat, &mut item.names.iter().map(|n| names.sym(cache, n)));
            let (selves, traits, dyns) = match &item.head {
                Some(h) => (
                    span(&mut syms.flat, &mut h.selves.iter().map(|n| names.sym(cache, n))),
                    span(&mut syms.flat, &mut h.traits.iter().map(|n| names.sym(cache, n))),
                    span(&mut syms.flat, &mut h.traits.iter().map(|t| names.sym(cache, &format!("dyn {}", t.rsplit("::").next().unwrap_or(t))))),
                ),
                None => Default::default(),
            };
            let members = span(&mut syms.flat, &mut item.members.iter().map(|m| names.sym(cache, &m.name)));
            list.push(ItemSyms { module, names: names_span, selves, traits, dyns, members });
        }
        item_syms.push(list);
    }
    Symbols { syms, file_module, items: item_syms }
}

/// The members of each trait, by the trait's name; each crate's boundary takes its own traits'.
fn trait_members(names: &demand::Names, cache: &mut demand::SymCache, files: &[FileInput<'_>], parsed: &[Arc<Vec<Item>>], symbols: &Symbols,
    parts: &mut [DemandPart], incoming: Option<&part::Boundary>,
) -> HashMap<Sym, Vec<Sym>> {
    let mut trait_members: HashMap<Sym, Vec<Sym>> = HashMap::default();
    if let Some(b) = incoming {
        for (n, m) in &b.traits { trait_members.entry(names.sym(cache, n)).or_default().extend(m.iter().map(|m| names.sym(cache, m))); }
    }
    for (f, items) in parsed.iter().enumerate() {
        for (i, item) in items.iter().enumerate() {
            if item.kind == Kind::Trait {
                if let Some(name) = item.names.first() {
                    let s = symbols.items[f][i];
                    trait_members.entry(symbols.syms.get(s.names)[0]).or_default().extend_from_slice(symbols.syms.get(s.members));
                    parts[files[f].ci].boundary.traits.entry(name.clone()).or_default().extend(item.members.iter().map(|m| m.name.clone()));
                }
            }
        }
    }
    trait_members
}

/// Builds the reverse indexes and queues what is selected from the start: the crate roots,
/// forced files, impls and global items.
#[inline(never)]
fn build_index(names: &demand::Names, cache: &mut demand::SymCache, files: &[FileInput<'_>], parsed: &[Arc<Vec<Item>>], symbols: &Symbols,
    trait_members: HashMap<Sym, Vec<Sym>>, state: &mut State,
) -> Index {
    let fits_u32 = files.len() <= u32::MAX as usize && parsed.iter().all(|items| items.len() <= u32::MAX as usize);
    if fits_u32 {
        build_index_with(names, cache, files, parsed, symbols, trait_members, state, |i| i as u32, FilePostings::Compact, ItemPostings::Compact)
    } else {
        build_index_with(names, cache, files, parsed, symbols, trait_members, state, |i| i, FilePostings::Wide, ItemPostings::Wide)
    }
}

fn build_index_with<I: Copy + Ord>(
    names: &demand::Names, cache: &mut demand::SymCache, files: &[FileInput<'_>], parsed: &[Arc<Vec<Item>>], symbols: &Symbols,
    trait_members: HashMap<Sym, Vec<Sym>>, state: &mut State, coordinate: impl Fn(usize) -> I,
    file_postings: impl Fn(FrozenIndex<I>) -> FilePostings, item_postings: impl Fn(FrozenIndex<(I, I)>) -> ItemPostings,
) -> Index {
    let mut declarations = Vec::new();
    // Impl headers are globally visible through the self-type/trait index,
    // even when no body reaches the module containing the impl. Concrete
    // candidates are keyed by self type; blanket/structural ones by trait.
    // Loading their declarations does not demand their method bodies.
    let mut impl_files = Vec::new();
    let mut modules = Vec::new();
    let mut users = Vec::new();
    let mut member_users = Vec::new();
    for (f, items) in parsed.iter().enumerate() {
        let file = coordinate(f);
        modules.push((symbols.file_module[f], file));
        declarations.push((symbols.file_module[f], file));
        for name in files[f].index.impls.iter().map(|(_, ty)| ty).chain(&files[f].index.blankets) {
            impl_files.push((names.sym(cache, name), file));
        }
        if files[f].root || files[f].force || files[f].surface.is_none() {
            let cause = if files[f].root { "crate-root" } else if files[f].force { "forced-file" } else { "no-surface" };
            state.reach_queue.add(f, || (cause.to_owned(), String::new()));
        }
        for (i, item) in items.iter().enumerate() {
            let posting = (file, coordinate(i));
            let s = symbols.items[f][i];
            for &name in symbols.syms.get(s.names) {
                declarations.push((name, file));
                users.push((name, posting));
            }
            for &member in symbols.syms.get(s.members) { member_users.push((member, posting)); }
            if files[f].force || item.global || item.head.is_some() { state.queue.insert((f, i)); }
            if item.head.is_some() {
                for &name in symbols.syms.get(s.selves).iter().chain(symbols.syms.get(s.traits)) { users.push((name, posting)); }
                for (&name, &dyn_member) in symbols.syms.get(s.traits).iter().zip(symbols.syms.get(s.dyns)) {
                    member_users.push((dyn_member, posting));
                    if let Some(members) = trait_members.get(&name) {
                        for &member in members { member_users.push((member, posting)); }
                    }
                }
            }
        }
    }
    Index {
        trait_members,
        declarations: file_postings(FrozenIndex::from_pairs(declarations)),
        impl_files: file_postings(FrozenIndex::from_pairs(impl_files)),
        modules: file_postings(FrozenIndex::from_pairs(modules)),
        users: item_postings(FrozenIndex::from_pairs(users)),
        member_users: item_postings(FrozenIndex::from_pairs(member_users)),
    }
}

/// Takes the pending names and members: each new one queues the files and items it can affect.
#[inline(never)]
fn absorb(cx: &ReachCx<'_, '_>, names: &demand::Names, state: &mut State) {
    for (strength, name) in state.pending.drain(..) {
        if state.declared.insert(name) {
            cx.index.declarations.for_each(name, |f| {
                if !state.reached[f] { state.reach_queue.add(f, || { let text = names.spelling_of(name); if cx.trace { state.trace.trigger[f] = Some(text.clone()); } ("name".to_owned(), text) }); }
            });
            cx.index.impl_files.for_each(name, |f| {
                if !state.reached[f] { state.reach_queue.add(f, || { let text = names.spelling_of(name); if cx.trace { state.trace.trigger[f] = Some(text.clone()); } ("impl-index".to_owned(), text) }); }
            });
            // Forwarding scopes matter even when a glob has no local item.
            if let Some(scope) = names.scope_of(name) {
                cx.index.modules.for_each(scope, |f| {
                    if !state.reached[f] { state.reach_queue.add(f, || { if cx.trace { state.trace.trigger[f] = Some(names.spelling_of(name)); } ("scope".to_owned(), names.spelling_of(scope)) }); }
                });
            }
        }
        if strength == Strength::Used && state.used.insert(name) {
            cx.index.users.for_each(name, |user| state.queue.insert(user));
        }
    }
    for name in std::mem::take(&mut state.pending_members) {
        if state.members.insert(name) { cx.index.member_users.for_each(name, |user| state.queue.insert(user)); }
    }
}

/// Reach file `f`: it declares its items, and its `use`/eager-body ranges are evaluated.
#[inline(never)]
fn reach<'p, 'a: 'p>(cx: &ReachCx<'p, 'a>, f: usize, why: (&str, &str), state: &mut State, work: &mut Vec<Work<'p>>) {
    if state.reached[f] { return; }
    state.reached[f] = true;
    state.reasons[f] = (why.0.to_owned(), why.1.to_owned());
    work.push(Work { file: f, module: cx.files[f].module, module_sym: cx.symbols.file_module[f], ranges: Vec::new(), strength: Strength::Declared, exclude: Exclude::Module(cx.symbols.file_module[f]) });
    // The loader resolves every loaded item's declaration.
    for (i, item) in cx.parsed[f].iter().enumerate() {
        if item.kind == Kind::Opaque { state.queue.insert((f, i)); }
        let mut declarations = Vec::new();
        let mut uses = Vec::new();
        match item.kind {
            Kind::Decl => declarations.push(item.range),
            Kind::Value if item.header != item.range => declarations.push(item.header),
            Kind::Value => uses.push(item.range),
            Kind::Trait => {
                declarations.push(item.header);
                declarations.extend(item.members.iter().map(|m| m.sig));
            }
            Kind::Impl => {
                declarations.push(item.header);
                declarations.extend(item.members.iter().filter(|m| !m.is_fn).map(|m| m.range));
            }
            // Trait imports, glob edges (their declaring scope) and
            // unexpanded item macros are observable without a lookup.
            Kind::Use | Kind::Opaque => uses.push(item.range),
            Kind::Fn | Kind::Mod | Kind::Macro => {}
        }
        let eager = |range: (usize, usize)| cx.files[f].tokens().is_some_and(|(_, toks)|
            cx.files[f].eager().is_some_and(|bodies| toks[range.0..range.1].iter()
                .any(|t| { let lo = t.lo; t.kind == T::OpenBrace && bodies.contains(&lo) })));
        if item.kind == Kind::Fn && eager(item.range) { uses.push(item.range); }
        uses.extend(item.members.iter().filter(|m| m.is_fn && eager(m.range)).map(|m| m.range));
        for nested in item.nested.iter().chain(item.members.iter().flat_map(|m| &m.nested)) {
            if nested.evaluated { uses.push(nested.range); } else { declarations.push(nested.range); }
        }
        let s = cx.symbols.items[f][i];
        if !declarations.is_empty() { work.push(Work { file: f, module: &item.module, module_sym: s.module, ranges: declarations, strength: Strength::Declared, exclude: Exclude::Names(s.names) }); }
        if !uses.is_empty() { work.push(Work { file: f, module: &item.module, module_sym: s.module, ranges: uses, strength: Strength::Used, exclude: Exclude::Names(Span::default()) }); }
    }
}

/// Why the closure selects item `(f, i)` now, if it does.
fn item_cause(cx: &ReachCx<'_, '_>, state: &State, f: usize, item: &Item, s: ItemSyms) -> Option<&'static str> {
    if cx.files[f].force { Some("forced") } else if item.global { Some("global") }
        else if item.kind == Kind::Opaque && state.reached[f] { Some("opaque") }
        else if cx.symbols.syms.get(s.names).iter().any(|&n| state.used.contains(n)) { Some("name") }
        else if let Some(h) = &item.head {
            let (selves, traits) = (cx.symbols.syms.get(s.selves), cx.symbols.syms.get(s.traits));
            let selected = if selves.is_empty() { true } else { selves.iter().any(|&x| state.used.contains(x)) };
            if !selected { None }
            else if h.inherent { Some(if selves.is_empty() { "impl-inherent-structural" } else { "impl-inherent" }) }
            else if traits.is_empty() { Some("impl-unresolved-trait") }
            else if traits.iter().any(|&t| state.used.contains(t)) { Some(if selves.is_empty() { "impl-unkeyed-trait-used" } else { "impl-trait-used" }) }
            // An absent member index is not evidence of a call.
            // In-scope/implicit traits are demanded by name above;
            // otherwise only a known called member selects an impl.
            else if traits.iter().any(|t| cx.index.trait_members.get(t).is_some_and(|ms| ms.iter().any(|&m| state.members.contains(m)))) { Some("impl-member") }
            else { None }
        } else { None }
}

/// Trace only: the name or member that selected an item of a file not yet reached.
fn item_trigger(cx: &ReachCx<'_, '_>, names: &demand::Names, state: &State, cause: Option<&str>, item: &Item, s: ItemSyms) -> Option<String> {
    match cause {
        Some("name") => cx.symbols.syms.get(s.names).iter().find(|&&n| state.used.contains(n)).map(|&n| names.spelling_of(n)),
        _ => item.head.as_ref().and_then(|_| cx.symbols.syms.get(s.selves).iter().find(|&&x| state.used.contains(x))
            .or_else(|| cx.symbols.syms.get(s.traits).iter().find(|&&t| state.used.contains(t))).map(|&n| names.spelling_of(n))
            .or_else(|| cx.symbols.syms.get(s.traits).iter().flat_map(|t| cx.index.trait_members.get(t).into_iter().flatten())
                .find(|&&m| state.members.contains(m)).map(|&m| format!(".{}", names.spelling_of(m))))),
    }
}

/// The reason recorded for the file an item reaches.
fn reach_reason(cx: &ReachCx<'_, '_>, state: &State, item: &Item, s: ItemSyms) -> String {
    match &item.head {
        Some(h) => format!("impl {:?} for {:?}{}", h.traits, h.selves,
            if h.inherent { " inherent" } else if cx.symbols.syms.get(s.traits).iter().any(|&t| state.used.contains(t)) { " trait-used" } else { " member-or-unknown" }),
        None => format!("{:?} {:?}", item.kind, item.names.first()),
    }
}

/// The ranges a used item's references come from (its members' bodies come as they are used).
fn used_ranges(item: &Item, force: bool) -> Vec<(usize, usize)> {
    match item.kind {
        Kind::Mod => Vec::new(),
        Kind::Trait => std::iter::once(item.header).chain(item.members.iter().map(|m| m.sig)).collect(),
        Kind::Impl => std::iter::once(item.header).chain(item.members.iter().filter(|m| !m.is_fn).map(|m| m.range)).collect(),
        Kind::Value => vec![item.header],
        Kind::Fn if item.cold && !force => vec![item.header],
        _ => vec![item.range],
    }
}

/// The newly used members' ranges of a used impl or trait.
fn member_ranges(cx: &ReachCx<'_, '_>, state: &mut State, (f, i): (usize, usize), item: &Item, s: ItemSyms) -> Vec<(usize, usize)> {
    // A trait implementation's methods are called by member name,
    // except through syntax/builtin expansion (the implicit std
    // traits) or a vtable (`dyn Trait` anywhere in used code).
    let whole_impl = item.kind == Kind::Impl && item.head.as_ref().is_some_and(|h| !h.inherent
        && (h.traits.is_empty() || cx.symbols.syms.get(s.traits).iter().zip(cx.symbols.syms.get(s.dyns)).any(|(&t, &d)| cx.implicit.contains(t) || state.members.contains(d))));
    let mut ranges = Vec::new();
    for (m, member) in item.members.iter().enumerate() {
        let flag = state.member_start[f][i] as usize + m;
        if state.member_used[f][flag] || !member.is_fn { continue; }
        let on = cx.files[f].force || whole_impl
            || (item.kind == Kind::Trait && !member.has_body) || state.members.contains(cx.symbols.syms.get(s.members)[m]);
        if on {
            if cx.trace { *state.trace.causes.entry(if whole_impl { "member-of-trait-impl".into() } else if cx.files[f].force { "member-forced".into() } else { format!("member-by-name {:?}", item.kind) }).or_insert(0) += 1; }
            state.member_used[f][flag] = true;
            if item.kind == Kind::Impl || member.has_body { ranges.push(member.range); }
        }
    }
    ranges
}

/// Looks at the queued items, smallest (file, item) first: selects the ones now used and
/// schedules their ranges.
#[inline(never)]
fn select_items<'p, 'a: 'p>(cx: &ReachCx<'p, 'a>, names: &demand::Names, state: &mut State, work: &mut Vec<Work<'p>>) {
    while let Some((f, i)) = state.queue.pop() {
        state.visits += 1;
        let item: &'p Item = &cx.parsed[f][i];
        let s = cx.symbols.items[f][i];
        let used = |ranges, work: &mut Vec<Work<'p>>| work.push(Work { file: f, module: &item.module, module_sym: s.module, ranges, strength: Strength::Used, exclude: Exclude::Names(Span::default()) });
        if !state.item_used[f][i] {
            let cause = item_cause(cx, state, f, item, s);
            if let Some(cause) = cause.filter(|_| cx.trace) { *state.trace.causes.entry(format!("{cause} {:?}", item.kind)).or_insert(0) += 1; }
            if cause.is_some() {
                state.item_used[f][i] = true;
                if !state.reached[f] {
                    if cx.trace { state.trace.trigger[f] = item_trigger(cx, names, state, cause, item, s); }
                    let why = reach_reason(cx, state, item, s);
                    reach(cx, f, ("item", &why), state, work);
                }
                let ranges = used_ranges(item, cx.files[f].force);
                if !ranges.is_empty() { used(ranges, work); }
            }
        }
        if state.item_used[f][i] && matches!(item.kind, Kind::Impl | Kind::Trait) {
            let ranges = member_ranges(cx, state, (f, i), item, s);
            if !ranges.is_empty() { used(ranges, work); }
        }
    }
}

/// A round's distinct evaluations.
struct Evaluations {
    /// per evaluation, the work entries it serves
    groups: Vec<Vec<usize>>,
    costs: Vec<usize>,
    input_ranges: usize,
    input_tokens: usize,
}

/// Reaching a declaration and then using it often schedules exactly the same ranges twice.
/// Evaluate that source once, retaining every original contribution (including its strength,
/// exclusions and position).
#[inline(never)]
fn distinct_evaluations(files: &[FileInput<'_>], work: &[Work<'_>]) -> Evaluations {
    let mut unique = HashMap::<(usize, &str, &[(usize, usize)]), usize>::default();
    let mut evaluations = Vec::<Vec<usize>>::new();
    let mut costs = Vec::<usize>::new();
    let mut input_ranges = 0usize;
    let mut input_tokens = 0usize;
    for (at, w) in work.iter().enumerate() {
        let cost = files[w.file].tokens().map_or(0, |(_, toks)| w.ranges.iter()
            .map(|&(lo, hi)| hi.min(toks.len()) - lo.min(toks.len())).sum::<usize>());
        input_ranges += w.ranges.len();
        input_tokens += cost;
        let key = (w.file, w.module, w.ranges.as_slice());
        if let Some(&evaluation) = unique.get(&key) {
            evaluations[evaluation].push(at);
        } else {
            unique.insert(key, evaluations.len());
            evaluations.push(vec![at]);
            costs.push(cost);
        }
    }
    Evaluations { groups: evaluations, costs, input_ranges, input_tokens }
}

/// Fixed, scope-local batches make lookup reuse independent of which worker wins the next
/// claim. Token weight splits large scopes; small scopes remain together. This is scheduling
/// granularity, not a limit. The heaviest come first.
fn batch_evaluations(files: &[FileInput<'_>], work: &[Work<'_>], evaluations: &[Vec<usize>], costs: &[usize], target: usize) -> Vec<(std::ops::Range<usize>, usize)> {
    let mut batches = Vec::new();
    let mut begin = 0;
    let mut cost = 0;
    for (at, group) in evaluations.iter().enumerate() {
        let first = &work[evaluations[begin][0]];
        let w = &work[group[0]];
        if at > begin && (cost >= target || files[first.file].ci != files[w.file].ci || first.module != w.module) {
            batches.push((begin..at, cost));
            begin = at;
            cost = 0;
        }
        cost += costs[at];
    }
    batches.push((begin..evaluations.len(), cost));
    // Start heavier batches first so a large scope does not become the tail.
    // Each batch still evaluates its ranges in their original order.
    batches.sort_unstable_by_key(|(batch, cost)| (std::cmp::Reverse(*cost), batch.start));
    batches
}

/// The names already known while a round's workers evaluate (read-only: each worker also
/// selects the names that are new to them, so the serial merge only moves sets and queues
/// those names).
#[derive(Clone, Copy)]
struct Seen<'s> { declared: &'s Bits, used: &'s Bits, members: &'s Bits }

/// One work entry's new names: (file, names with their strength, members).
type Found = (usize, Vec<(Strength, Sym)>, Vec<Sym>);

/// A round as its workers share it.
struct Round<'r, 'p> {
    work: &'r [Work<'p>],
    evaluations: &'r [Vec<usize>],
    batches: &'r [(std::ops::Range<usize>, usize)],
    next: std::sync::atomic::AtomicUsize,
    seen: Seen<'r>,
    /// per crate (parts index), merged from the workers as each finishes
    accumulated: &'r [relax_session::sync::Mutex<Accumulated>],
}

/// One reference worker: evaluates batches until none are left. Returns each work entry's new
/// names and the lookup counts.
#[inline(never)]
fn evaluate_batches(cx: &ReachCx<'_, '_>, names: &demand::Names, round: &Round<'_, '_>) -> (Vec<(usize, Found)>, [usize; 4]) {
    let Round { work, evaluations, batches, next, seen, accumulated } = round;
    let profile = cx.profile;
    let _mem = crate::memstat::tag(crate::memstat::Tag::Planner);
    let cpu = std::time::Instant::now();
    let mut out = Vec::new();
    let mut local: HashMap<usize, Accumulated> = HashMap::default();
    let mut counts = [0usize; 4];
    let mut lookups = demand::Lookups::default();
    let (mut refs, mut found, mut mine) = (Vec::<Sym>::new(), Vec::<Sym>::new(), Vec::<Sym>::new());
    let _profile = crate::load_profile::span(profile, "rust-demand-reference-worker", "load");
    loop {
        let at = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let Some((batch, _)) = batches.get(at) else { break; };
        for group in &evaluations[batch.clone()] {
            let w = &work[group[0]];
            let needs_members = group.iter().any(|&at| work[at].strength == Strength::Used);
            refs.clear();
            found.clear();
            if let Some((src, toks)) = cx.files[w.file].tokens() {
                for &(lo, hi) in &w.ranges {
                    let slice = &toks[lo.min(toks.len())..hi.min(toks.len())];
                    names.references_shared(cx.files[w.file].ci, w.module, src, slice, &mut lookups, &mut refs);
                    if needs_members { member_names(names, src, slice, &mut found, lookups.cache()); }
                }
            }
            if w.ranges.is_empty() { refs.push(w.module_sym); }
            refs.sort_unstable(); refs.dedup();
            found.sort_unstable(); found.dedup();
            for &at in group.iter() {
                let w = &work[at];
                mine.clear();
                mine.extend_from_slice(&refs);
                let found: &[Sym] = if w.strength != Strength::Used { &[] } else { &found };
                let module_exclude = [match w.exclude { Exclude::Module(s) => s, _ => 0 }];
                let excluded: &[Sym] = match w.exclude { Exclude::Module(_) => &module_exclude, Exclude::Names(span) => &cx.symbols.syms.flat[span.0 as usize..(span.0 + span.1) as usize] };
                for &name in excluded {
                    // A loaded type/trait needs its indexed impl
                    // declarations even without a body-use edge.
                    // Record this in the crate boundary as well.
                    if w.strength == Strength::Declared && names.is_type_sym(name) { insert_sorted(&mut mine, name); }
                    else if !w.ranges.is_empty() { if let Ok(p) = mine.binary_search(&name) { mine.remove(p); } }
                }
                let fresh: Vec<_> = mine.iter().filter(|&&name| !seen.declared.contains(name)
                    || w.strength == Strength::Used && !seen.used.contains(name)).map(|&name| (w.strength, name)).collect();
                let fresh_members: Vec<_> = found.iter().filter(|&&name| !seen.members.contains(name)).copied().collect();
                let acc = local.entry(cx.files[w.file].ci).or_default();
                if w.strength == Strength::Used { acc.used.extend(mine.iter().copied()); } else { acc.declared.extend(mine.iter().copied()); }
                acc.members.extend(found.iter().copied());
                out.push((at, (w.file, fresh, fresh_members)));
            }
        }
        for (total, count) in counts.iter_mut().zip([lookups.hits, lookups.misses, lookups.glob_queries, lookups.glob_bindings]) { *total += count; }
        (lookups.hits, lookups.misses, lookups.glob_queries, lookups.glob_bindings) = (0, 0, 0, 0);
    }
    for (ci, acc) in local {
        let mut total = accumulated[ci].lock().unwrap();
        total.declared.extend(acc.declared); total.used.extend(acc.used); total.members.extend(acc.members);
    }
    if cx.trace { eprintln!("rs-items-eval: worker_us={} hits={} misses={}", cpu.elapsed().as_micros(), counts[0], counts[1]); }
    (out, counts)
}

/// Evaluates a round's scheduled work on workers and returns what it found, in work order.
#[inline(never)]
fn evaluate_round(cx: &ReachCx<'_, '_>, names: &demand::Names, state: &State, work: &[Work<'_>], jobs: usize,
    accumulated: &[relax_session::sync::Mutex<Accumulated>],
) -> Vec<(usize, Found)> {
    let Evaluations { groups: evaluations, costs, input_ranges, input_tokens } = distinct_evaluations(cx.files, work);
    let tokens = costs.iter().sum::<usize>();
    let ranges = evaluations.iter().map(|group| work[group[0]].ranges.len()).sum::<usize>();
    let target = tokens.div_ceil(jobs.max(1)).max(1);
    let batches = batch_evaluations(cx.files, work, &evaluations, &costs, target);
    let eval_started = std::time::Instant::now();
    let round = Round { work, evaluations: &evaluations, batches: &batches, next: Default::default(),
        seen: Seen { declared: &state.declared, used: &state.used, members: &state.members }, accumulated };
    let evaluation = crate::load_profile::span(cx.profile, "rust-demand-reference-eval", "load");
    let evaluated = crate::pool::scope(|scope| {
        let handles: Vec<_> = (0..jobs.max(1).min(batches.len())).map(|_| {
            let round = &round;
            scope.spawn(move || evaluate_batches(cx, names, round))
        }).collect();
        handles.into_iter().map(|h| h.join().expect("rs item reference worker")).collect::<Vec<_>>()
    });
    let visits = state.visits;
    let mut results = Vec::with_capacity(work.len());
    let mut counts = [0usize; 4];
    for (out, worker_counts) in evaluated {
        results.extend(out);
        for (total, count) in counts.iter_mut().zip(worker_counts) { *total += count; }
    }
    // Dynamic work claiming changes neither contribution order, first-demand
    // provenance nor publication order. Lookup counts are deterministic too.
    results.sort_unstable_by_key(|(at, _)| *at);
    drop(evaluation);
    if cx.profile {
        eprintln!("rust-demand-reference-work: work={} evaluations={} batches={} input_ranges={input_ranges} ranges={ranges} input_tokens={input_tokens} tokens={tokens} hits={} misses={} glob_queries={} glob_bindings={} visits={visits}",
            work.len(), evaluations.len(), batches.len(), counts[0], counts[1], counts[2], counts[3]);
    }
    if cx.trace { eprintln!("rs-items-eval-round: wall_us={}", eval_started.elapsed().as_micros()); }
    results
}

/// Trace only: the causes and the files that only declare.
fn report_trace(cx: &ReachCx<'_, '_>, state: &State) {
    let (files, n) = (cx.files, cx.files.len());
    let mut by_cause: Vec<_> = state.trace.causes.iter().collect();
    by_cause.sort_unstable();
    for (cause, count) in by_cause { eprintln!("rs-items-cause: {count} {cause}"); }
    let declaration_only = (0..n).filter(|&f| state.reached[f] && !state.item_used[f].iter().any(|u| *u)).count();
    eprintln!("rs-items: reached={} declaration-only={declaration_only}", state.reached.iter().filter(|r| **r).count());
    for f in (0..n).filter(|&f| state.reached[f] && !state.item_used[f].iter().any(|u| *u)) { eprintln!("rs-items-declaration-only: {:?} {:?}", files[f].module, state.reasons[f]); }
}

/// Trace only: per reached file, the file whose reference first reached it, and that key.
fn trace_parents(trace: Trace) -> Vec<Option<(Option<usize>, String)>> {
    if trace.on {
        trace.trigger.into_iter().map(|key| key.map(|key| {
            let from = match key.strip_prefix('.') { Some(m) => trace.member_origin.get(m), None => trace.origin.get(&key) };
            (from.copied(), key)
        })).collect()
    } else { Vec::new() }
}

/// RELAX_PLAN_DUMP=<file>: the selection itself (reached files, used items and members, and every
/// crate's folded boundary names), sorted, to diff one planner implementation against another.
fn dump_files(cx: &ReachCx<'_, '_>, state: &State) -> Vec<String> {
    cx.files.iter().enumerate().map(|(f, file)| {
        let parsed = &cx.parsed[f];
        let used: Vec<String> = parsed.iter().enumerate().filter(|(i, _)| state.item_used[f][*i])
            .map(|(i, item)| format!("{i}:{:?}:{:?}:{}", item.kind, item.names, (0..item.members.len()).map(|m| if state.member_used[f][state.member_start[f][i] as usize + m] { '1' } else { '0' }).collect::<String>())).collect();
        format!("file ci={} {} module={} reached={} items={} used={used:?}", file.ci, file.path, file.module, state.reached[f], parsed.len())
    }).collect()
}

/// Folds each crate's boundary names into its part, and writes the dump.
#[inline(never)]
fn publish_boundaries(cx: &ReachCx<'_, '_>, names: &demand::Names, state: &State, accumulated: Vec<relax_session::sync::Mutex<Accumulated>>, parts: &mut [DemandPart]) {
    let render = |set: HashSet<Sym>| -> BTreeSet<String> {
        let mut text: Vec<String> = set.into_iter().map(|s| names.spelling_of(s)).collect();
        text.sort_unstable();
        text.into_iter().collect()
    };
    let dump = std::env::var_os("RELAX_PLAN_DUMP");
    let mut dump_lines = if dump.is_some() { dump_files(cx, state) } else { Vec::new() };
    // Each crate's boundary: its folded names, a declaration only where nothing used it.
    for (ci, acc) in accumulated.into_iter().enumerate() {
        let Accumulated { mut declared, used, members } = acc.into_inner().unwrap();
        if declared.is_empty() && used.is_empty() && members.is_empty() { continue; }
        if dump.is_some() {
            let mut text = String::new();
            for (tag, set) in [("declared", &declared), ("used", &used), ("members", &members)] {
                for name in set { use std::fmt::Write as _; let _ = writeln!(text, "boundary ci={ci} {tag} {}", names.spelling_of(*name)); }
            }
            dump_lines.push(text);
        }
        declared.retain(|name| !used.contains(name));
        let boundary = &mut parts[ci].boundary;
        boundary.declared = render(declared); boundary.used = render(used); boundary.members = render(members);
    }
    if let Some(path) = dump {
        dump_lines.sort_unstable();
        let mut out = dump_lines.join("\n");
        out.push('\n');
        let _ = std::fs::write(path, out);
    }
}

/// Each crate's reached files and item counts.
fn publish_counts(files: &[FileInput<'_>], parsed: &[Arc<Vec<Item>>], reached: &[bool], item_used: &[Vec<bool>], parts: &mut [DemandPart]) {
    for file in files.iter() { parts[file.ci].key = 0; parts[file.ci].reached.clear(); parts[file.ci].counts = (0, 0); }
    for (f, (file, reached)) in files.iter().zip(reached).enumerate() {
        parts[file.ci].counts.0 += parsed[f].len();
        parts[file.ci].counts.1 += item_used[f].iter().filter(|used| **used).count();
        if *reached { parts[file.ci].reached.insert(file.path.to_owned()); }
    }
}

pub fn closure(names: &mut demand::Names, files: &mut [FileInput<'_>], seeds: BTreeSet<String>, implicit: &BTreeSet<String>, jobs: usize,
    profile: bool, parts: &mut [DemandPart], incoming: Option<&part::Boundary>,
) -> Closure {
    let entry = std::time::Instant::now();
    for file in files.iter() {
        parts[file.ci].boundary = part::Boundary::default();
    }
    let names: &demand::Names = &*names;
    let mut cache = demand::SymCache::default();
    // per crate (parts index), merged from the workers as each finishes
    let accumulated: Vec<relax_session::sync::Mutex<Accumulated>> = (0..parts.len()).map(|_| Default::default()).collect();
    // Splits/raw heads were built by outline workers and qualified as each
    // crate's namespace was prepared; each item list is moved, never cloned.
    let parsed: Vec<Arc<Vec<Item>>> = files.iter_mut().map(|f| std::mem::take(&mut f.items)).collect();
    let files: &[FileInput<'_>] = files;
    let symbols = intern(names, &mut cache, files, &parsed);
    let trait_members = trait_members(names, &mut cache, files, &parsed, &symbols, parts, incoming);
    let implicit: Bits = { let mut bits = Bits::default(); for n in implicit { bits.insert(names.sym(&mut cache, n)); } bits };
    let trace = std::env::var_os("RELAX_ITEMS_TRACE").is_some();
    let mut state = State::new(&parsed, trace);
    let index = build_index(names, &mut cache, files, &parsed, &symbols, trait_members, &mut state);
    let cx = ReachCx { files, parsed: &parsed, symbols, index, implicit, profile, trace };
    let started = std::time::Instant::now();
    if trace { eprintln!("rs-items-prep: {:?}", entry.elapsed()); }
    state.pending = seeds.into_iter().map(|name| (Strength::Used, names.sym(&mut cache, &name))).collect();
    if let Some(incoming) = incoming {
        state.pending.extend(incoming.declared.iter().map(|n| (Strength::Declared, names.sym(&mut cache, n))));
        state.pending.extend(incoming.used.iter().map(|n| (Strength::Used, names.sym(&mut cache, n))));
        state.pending_members.extend(incoming.members.iter().map(|n| names.sym(&mut cache, n)));
    }
    let mut spent = [std::time::Duration::ZERO; 4];
    loop {
        let mut work: Vec<Work<'_>> = Vec::new();
        let t0 = std::time::Instant::now();
        absorb(&cx, names, &mut state);
        let t1 = std::time::Instant::now();
        spent[0] += t1 - t0;
        for (f, why) in state.reach_queue.take() {
            reach(&cx, f, (&why.0, &why.1), &mut state, &mut work);
        }
        let t2 = std::time::Instant::now();
        spent[1] += t2 - t1;
        select_items(&cx, names, &mut state, &mut work);
        spent[2] += t2.elapsed();
        if trace { eprintln!("rs-items-round: spent={spent:?} work={} ranges={} visits={} at={:?}", work.len(), work.iter().map(|w| w.ranges.len()).sum::<usize>(), state.visits, started.elapsed()); }
        if work.is_empty() {
            if state.reach_queue.is_empty() && state.queue.is_empty() { break; }
            continue;
        }
        work.sort_by(|a, b| (files[a.file].ci, a.module).cmp(&(files[b.file].ci, b.module)));
        let results = evaluate_round(&cx, names, &state, &work, jobs, &accumulated);
        let t3 = std::time::Instant::now();
        for (_, (f, fresh, found)) in results {
            if trace {
                for (_, name) in &fresh { state.trace.origin.entry(names.spelling_of(*name)).or_insert(f); }
                for &name in &found { state.trace.member_origin.entry(names.spelling_of(name)).or_insert(f); }
            }
            state.pending.extend(fresh);
            state.pending_members.extend(found);
        }
        spent[3] += t3.elapsed();
    }
    if trace { report_trace(&cx, &state); }
    let items = parsed.iter().map(|items| items.len()).sum();
    let used_items = state.item_used.iter().map(|v| v.iter().filter(|u| **u).count()).sum();
    publish_boundaries(&cx, names, &state, accumulated, parts);
    publish_counts(files, &parsed, &state.reached, &state.item_used, parts);
    let State { reached, reasons, trace, .. } = state;
    Closure { reached, reasons, items, used_items, parents: trace_parents(trace) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frozen_index_dense_sparse_dedup_order_and_late_syms() {
        let empty = FrozenIndex::<u32>::from_pairs(vec![]);
        assert!(matches!(empty, FrozenIndex::Empty));
        assert!(empty.get(0).is_empty() && empty.get(u32::MAX).is_empty());

        let dense = FrozenIndex::from_pairs(vec![
            (12, (2, 1)), (10, (4, 0)), (12, (0, 3)), (20, (1, 0)), (12, (2, 1)),
        ]);
        assert!(matches!(dense, FrozenIndex::Dense { .. }));
        assert_eq!(dense.get(12), &[(0, 3), (2, 1)]);
        assert_eq!(dense.get(10), &[(4, 0)]);
        assert_eq!(dense.get(20), &[(1, 0)]);
        for sym in [0, 9, 11, 21, u32::MAX] { assert!(dense.get(sym).is_empty(), "{sym}"); }
        let zero_based = FrozenIndex::from_pairs(vec![(0, 1)]);
        assert!(zero_based.get(u32::MAX).is_empty());

        let sparse = FrozenIndex::from_pairs(vec![(100_000, 4), (5, 3), (5, 1), (5, 3)]);
        assert!(matches!(sparse, FrozenIndex::Sparse { .. }));
        assert_eq!(sparse.get(5), &[1, 3]);
        assert_eq!(sparse.get(100_000), &[4]);
        for sym in [0, 50_000, 100_001, u32::MAX] { assert!(sparse.get(sym).is_empty(), "{sym}"); }

        let files = FilePostings::Wide(FrozenIndex::from_pairs(vec![(5, usize::MAX), (5, 1)]));
        let items = ItemPostings::Wide(FrozenIndex::from_pairs(vec![(5, (usize::MAX, 0)), (5, (1, usize::MAX))]));
        let mut file_ids = Vec::new();
        let mut item_ids = Vec::new();
        files.for_each(5, |file| file_ids.push(file));
        items.for_each(5, |item| item_ids.push(item));
        assert_eq!(file_ids, [1, usize::MAX]);
        assert_eq!(item_ids, [(1, usize::MAX), (usize::MAX, 0)]);
    }
}
