#![forbid(unsafe_code)]
//! CSS Values 5 `attr()` and unified `var()`/`attr()` substitution with joint
//! cycle detection, `@property` syntax checks, and `attr()`-taint URL security.

use crate::registered::{matches_syntax, Registry, Syntax, SyntaxType};
use crate::scoping::{RevertKind, Stage};
use crate::shorthand::{trim, CustomDecl, Prepared};
use crate::style::CustomProperties;
use crate::tokenizer::{block_end, tokenize, Token};
use crate::values::{comp_ident, dashed_ident, unwrap_braces};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

thread_local! {
    /// Custom properties whose winning normal declaration carries an `attr()`-derived value
    /// from an animation or a transition (CSS Values 5 §7.7), for the cascade in progress.
    static EXTRA_TAINT: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Marks `names` as `attr()`-tainted for the cascades run while the guard lives.
pub(crate) struct ExtraTaintGuard(Vec<String>);

impl ExtraTaintGuard {
    pub(crate) fn push(names: &[String]) -> Self {
        Self(EXTRA_TAINT.with(|t| std::mem::replace(&mut *t.borrow_mut(), names.to_vec())))
    }
}

impl Drop for ExtraTaintGuard {
    fn drop(&mut self) {
        EXTRA_TAINT.with(|t| *t.borrow_mut() = std::mem::take(&mut self.0));
    }
}

fn extra_tainted(name: &str) -> bool {
    EXTRA_TAINT.with(|t| t.borrow().iter().any(|n| n == name))
}

/// True while an [`ExtraTaintGuard`] marks any name.
pub(crate) fn extra_taint_active() -> bool {
    EXTRA_TAINT.with(|t| !t.borrow().is_empty())
}

/// Substitutes `var()` and `attr()` in a keyframe's custom property value against `custom`,
/// returning the tokens and whether any of them is `attr()`-tainted: from an `attr()` here or
/// from a variable named in `tainted_names`.
pub fn substitute_keyframe_custom<F: Fn(&str) -> Option<String>>(
    tokens: &[Token],
    custom: &CustomProperties,
    tainted_names: &[String],
    attr: &F,
) -> Option<(Vec<Token>, bool)> {
    let mut sctx = SubstCtx { attr, attr_stack: Vec::new(), if_env: None };
    let tagged = sctx.substitute(tokens, &mut |n| {
        let v = custom.get(n).cloned()?;
        let taint = tainted_names.iter().any(|t| t == n).then(|| Arc::new(vec![true; v.len()]));
        Some((v, taint))
    }, 0)?;
    Some(untag(tagged))
}

pub(crate) const MAX_DEPTH: usize = 32;
pub(crate) use crate::values::MAX_SUBSTITUTED_TOKENS as MAX_TOKENS;

pub(crate) use crate::attr_ns::*;

/// Resolved tokens and, when needed, the `attr()` taint of each token.
pub(crate) type ResolvedVar = (Arc<Vec<Token>>, Option<Arc<Vec<bool>>>);
type SubstitutionSpan = (std::ops::Range<usize>, String);
pub(crate) type Lookup<'a> = dyn FnMut(&str) -> Option<ResolvedVar> + 'a;

/// Substitution context shared across custom properties and regular properties.
pub(crate) struct SubstCtx<'a, F: Fn(&str) -> Option<String>> {
    attr: &'a F,
    // Each active attribute value is marked if it participates in a cycle.
    attr_stack: Vec<(String, bool)>,
    pub(crate) if_env: Option<crate::if_fn::IfEnv<'a>>,
}

impl<'a, F: Fn(&str) -> Option<String>> SubstCtx<'a, F> {
    /// A context for a value resolved on this one's behalf.
    pub(crate) fn child(&self) -> SubstCtx<'a, F> {
        SubstCtx { attr: self.attr, attr_stack: self.attr_stack.clone(), if_env: self.if_env }
    }

    pub(crate) fn substitute(
        &mut self,
        tokens: &[Token],
        get_var: &mut Lookup<'_>,
        depth: usize,
    ) -> Option<Vec<Tagged>> {
        self.substitute_recording(tokens, get_var, depth, None)
    }

    /// Static function arguments can be parsed directly from the declaration.
    pub(crate) fn resolve_input<'t>(
        &mut self,
        tokens: &'t [Token],
        get_var: &mut Lookup<'_>,
        depth: usize,
    ) -> Option<(Cow<'t, [Token]>, bool)> {
        if !contains_subst(tokens) { return Some((Cow::Borrowed(tokens), false)); }
        let (tokens, tainted) = untag(self.substitute(tokens, get_var, depth + 1)?);
        Some((Cow::Owned(tokens), tainted))
    }

    /// A tainted name taints the whole value selected by that name, even a fallback.
    pub(crate) fn substitute_tainted(
        &mut self,
        tokens: &[Token],
        get_var: &mut Lookup<'_>,
        depth: usize,
        tainted: bool,
    ) -> Option<Vec<Tagged>> {
        let mut result = self.substitute(tokens, get_var, depth + 1)?;
        if tainted {
            for (_, t) in &mut result { *t = true; }
        }
        Some(result)
    }

    fn substitute_recording(
        &mut self,
        tokens: &[Token],
        get_var: &mut Lookup<'_>,
        depth: usize,
        mut spans: Option<&mut Vec<SubstitutionSpan>>,
    ) -> Option<Vec<Tagged>> {
        if depth > MAX_DEPTH {
            return None;
        }
        let mut out: Vec<Tagged> = Vec::with_capacity(tokens.len());
        let mut i = 0;
        let mut failed = false;
        while i < tokens.len() {
            let token = &tokens[i];
            let call = match token {
                Token::Function(name) => Substitution::named(name).map(|kind| (kind, name)),
                _ => None,
            };
            let Some((kind, name)) = call else {
                if !failed {
                    out.push((token.clone(), false));
                }
                i += 1;
                continue;
            };
            let end = block_end(tokens, i);
            let args = &tokens[i + 1..end];
            i = end + 1;
            // Keep visiting var() dependencies after a failure for cycle detection.
            let value = match kind {
                Substitution::Var => {
                    let record = spans.as_deref_mut().map(|spans| (spans, out.len()));
                    self.eval_var(args, get_var, depth, failed, record)
                }
                _ if failed => continue,
                Substitution::Env => self.eval_env(args, get_var, depth),
                Substitution::Attr => self.eval_attr(args, get_var, depth),
                Substitution::If => crate::if_fn::eval_if(self, args, get_var, depth),
                Substitution::Inherit => crate::values_fn::eval_inherit(self, args, get_var, depth),
                Substitution::Custom => crate::function::call(self, name, args, get_var, depth),
                Substitution::RandomItem => self.eval_random_item(args, get_var, depth),
                Substitution::Ident => crate::values_fn::eval_ident(self, args, get_var, depth),
            };
            let Some(value) = value else {
                failed = true;
                continue;
            };
            if out.len() + value.len() > MAX_TOKENS {
                return None;
            }
            out.extend(value);
        }
        (!failed).then_some(out)
    }

    /// `random-item(<random-key>, items…)`: substitutes the key, picks one item
    /// by the key's base value, then substitutes only that item.
    fn eval_random_item(
        &mut self,
        args: &[Token],
        get_var: &mut Lookup<'_>,
        depth: usize,
    ) -> Option<Vec<Tagged>> {
        let (key, items) = crate::random_fn::split_item_args(args)?;
        let (key, _) = untag(self.substitute(key, get_var, depth + 1)?);
        let element = crate::values::unit_extras().random_element;
        let index = crate::random_fn::pick_item(&key, items.len(), args, element)?;
        let item = trim(unwrap_braces(trim(items[index])));
        if item.is_empty() {
            return None;
        }
        self.substitute(item, get_var, depth + 1)
    }

    fn eval_var(
        &mut self,
        args: &[Token],
        get_var: &mut Lookup<'_>,
        depth: usize,
        skip_fallback: bool,
        record: Option<(&mut Vec<SubstitutionSpan>, usize)>,
    ) -> Option<Vec<Tagged>> {
        let (head, fallback) = checked_args(args)?;
        // Unlike inherit(), an invalid substituted var() name can use its fallback.
        let (head, tainted) = self.resolve_input(trim(head), get_var, depth).unwrap_or_default();
        if let Some(name) = dashed_ident(trim(unwrap_braces(&head))) {
            if let Some((value, taint)) = get_var(name) {
                if skip_fallback { return None; }
                if !contains_subst(&value) {
                    if let Some((spans, start)) = record {
                        spans.push((start..start + value.len(), name.to_owned()));
                    }
                    return Some(tag_slice(&value, tainted, taint.as_deref().map(Vec::as_slice)));
                }
                let tainted = tainted || taint.is_some_and(|v| v.iter().any(|&b| b));
                return self.substitute_tainted(&value, get_var, depth, tainted);
            }
        }
        if skip_fallback { return None; }
        self.substitute_tainted(fallback?, get_var, depth, tainted)
    }

    fn eval_env(
        &mut self,
        args: &[Token],
        get_var: &mut Lookup<'_>,
        depth: usize,
    ) -> Option<Vec<Tagged>> {
        let (head, fallback) = crate::values::split_var_args(args);
        let (head, tainted) = self.resolve_input(unwrap_braces(head), get_var, depth)?;
        let (name, indexed) = crate::values::env_reference(&head)?;
        if !indexed {
            if let Some(tok) = crate::values::env_value(name) {
                return Some(vec![(tok, tainted)]);
            }
        }
        self.substitute_tainted(unwrap_braces(trim(fallback?)), get_var, depth, tainted)
    }

    fn eval_attr(
        &mut self,
        args: &[Token],
        get_var: &mut Lookup<'_>,
        depth: usize,
    ) -> Option<Vec<Tagged>> {
        let (head, fallback) = checked_args(args)?;
        let input = self.resolve_input(unwrap_braces(head), get_var, depth);
        let Some((attr_name, attr_type)) = input.and_then(|(head, _)| parse_attr_head(&head)) else {
            return self.substitute(fallback?, get_var, depth + 1);
        };

        if let Some(at) = self.attr_stack.iter().position(|(name, _)| name == &attr_name) {
            for (_, cyclic) in &mut self.attr_stack[at..] { *cyclic = true; }
            return None;
        }
        // Names keep their case (SVG `viewBox`); HTML stores its attribute names
        // lowercased, so an exact miss retries the ASCII-lowercase name.
        let found = (self.attr)(&attr_name).or_else(|| {
            attr_name.bytes().any(|b| b.is_ascii_uppercase()).then(|| (self.attr)(&attr_name.to_ascii_lowercase())).flatten()
        });
        if let Some(raw_val) = found {
            match attr_type {
                AttrType::LegacyString | AttrType::RawString => {
                    return Some(vec![(Token::String(raw_val.into()), true)]);
                }
                AttrType::Number | AttrType::Percent | AttrType::Unit(_) => {
                    let toks = tokenize(&raw_val);
                    if let [number @ Token::Number { value, is_integer, has_sign }] = trim(&toks) {
                        let token = match &attr_type {
                            AttrType::Percent => Token::Percentage(*value),
                            AttrType::Unit(unit) => Token::Dimension {
                                value: *value, unit: unit.into(), is_integer: *is_integer, has_sign: *has_sign,
                            },
                            _ => number.clone(),
                        };
                        return Some(vec![(token, true)]);
                    }
                }
                AttrType::Syntax(ref syn) => {
                    let mut toks = tokenize(&raw_val);
                    crate::random_fn::canonicalize_early(&mut toks);
                    let sub_toks = if contains_subst(&toks) {
                        self.attr_stack.push((attr_name, false));
                        let s = self.substitute(&toks, get_var, depth + 1).map(|v| untag(v).0);
                        let (_, cyclic) = self.attr_stack.pop()?;
                        if cyclic { None } else { s }
                    } else {
                        Some(toks)
                    };
                    if let Some(sub_toks) = sub_toks {
                        let t = trim(&sub_toks);
                        if matches_attr_syntax(&syn, t) {
                            if t.is_empty() {
                                return Some(vec![(Token::Whitespace, true)]);
                            }
                            let normalize = !matches!(syn, AttrSyntax::Universal);
                            let result = t.iter().cloned().map(|mut token| {
                                if normalize {
                                    if let Token::Dimension { unit, .. } = &mut token {
                                        *unit = unit.to_ascii_lowercase().into();
                                    }
                                }
                                (token, true)
                            }).collect();
                            return Some(result);
                        }
                    }
                }
            }
        }
        // Missing attribute or failed parse: use fallback, or `""` for raw-string without fallback.
        if let Some(fb) = fallback {
            return self.substitute(fb, get_var, depth + 1);
        }
        if matches!(attr_type, AttrType::LegacyString) {
            return Some(vec![(Token::String(Default::default()), true)]);
        }
        None
    }
}

/// Font metrics and the foreground are resolved after custom property substitution.
/// Record which registered values need those metrics and which font properties
/// themselves read such values (Properties and Values API §3.2).
#[derive(Default)]
pub(crate) struct RegisteredReads {
    pub font_relative: bool,
    pub line_relative: bool,
    pub line_substitution: bool,
    // Font descriptors read parent metrics. Their inputs must keep those
    // computed values when the rest of the cascade switches to the new face.
    parent_metrics: HashMap<String, Option<ResolvedVar>>,
    pub current_color: bool,
    pub font_cycle: bool,
    pub line_cycle: bool,
}

#[derive(Default)]
struct UnitGraph<'a> {
    // Edges are actual lookups, excluding unused var() fallbacks.
    reads: HashMap<&'a str, Vec<String>>,
    font: HashSet<&'a str>,
    line: HashSet<&'a str>,
    root: bool,
    current_color: bool,
}

impl<'a> UnitGraph<'a> {
    fn record(&mut self, name: &'a str, value: &[Token]) {
        for token in value {
            match token {
                Token::Ident(s) if s.eq_ignore_ascii_case("currentcolor") => self.current_color = true,
                Token::Dimension { unit, .. } => {
                    let unit = crate::values::lowercase(unit);
                    let local = if self.root { unit.strip_prefix('r').unwrap_or(&unit) } else { &unit };
                    if matches!(local, "em" | "ex" | "cap" | "ch" | "ic" | "lh") {
                        self.font.insert(name);
                    }
                    if local == "lh" { self.line.insert(name); }
                }
                _ => {}
            }
        }
    }

    /// Build reverse edges during one walk of the reachable declarations, then
    /// follow them from typed values that depend on this metric. O(vertices + edges).
    fn cycles<'g>(&'g self, roots: &'g [String], mut dependent: impl FnMut(&str) -> bool) -> HashSet<&'g str> {
        let mut users: HashMap<_, Vec<&str>> = roots.iter().map(|n| (n.as_str(), Vec::new())).collect();
        let mut pending: Vec<_> = users.keys().copied().collect();
        let mut cyclic = HashSet::new();
        while let Some(reader) = pending.pop() {
            if dependent(reader) { cyclic.insert(reader); }
            let Some(names) = self.reads.get(reader) else { continue };
            for name in names {
                users.entry(name).or_insert_with(|| {
                    pending.push(name);
                    Vec::new()
                }).push(reader);
            }
        }
        pending.extend(cyclic.iter().copied());
        while let Some(name) = pending.pop() {
            for &user in &users[name] {
                if cyclic.insert(user) { pending.push(user); }
            }
        }
        cyclic
    }
}

/// Pass 1: resolves custom properties with unified `var()` and `attr()` substitution,
/// joint cycle detection, `@property` syntax checks, and per-token `attr()`-taint tracking.
pub(crate) fn resolve_custom_properties<'a, 'r, F: Fn(Stage, &str) -> Option<String>>(
    seq: impl Iterator<Item = (&'a Prepared, Stage)>,
    parent: &Arc<CustomProperties>,
    rule_registry: &dyn Fn(Stage) -> &'r Registry,
    if_env: crate::if_fn::IfEnv<'_>,
    attr: &F,
    is_root: bool,
    early: Option<&RegisteredReads>,
) -> (Arc<CustomProperties>, TaintMap, RegisteredReads) {
    let registry = if_env.registry;
    let parent_taint = if_env.parent_taint;
    let mut reads = RegisteredReads::default();
    use crate::PropId as P;
    const METRICS: &[P] = &[P::FontSize, P::LineHeight, P::FontWeight, P::FontStyle,
        P::FontWidth, P::FontSizeAdjust, P::FontFeatureSettings, P::FontVariationSettings];
    let mut metrics = [None; METRICS.len()];
    let base = registry.base(parent, &if_env.length_ctx);
    let mut declared: Option<Declarations<'_>> = None;
    for (p, st) in seq {
        if !registry.is_empty() {
            let (id, value) = match p {
                Prepared::WithVar(v) => {
                    let source = Some((v.tokens.as_ref(), st));
                    let name = crate::style::canonical_property(&v.name);
                    if name == "font" { metrics.fill(source); }
                    (P::from_name(name), source)
                }
                Prepared::Longhand(id, _) | Prepared::Fast(id, _) | Prepared::CssWide(id, _) => (Some(*id), None),
                _ => (None, None),
            };
            if let Some(i) = id.and_then(|id| METRICS.iter().position(|m| *m == id)) {
                metrics[i] = value;
            }
        }
        if let Prepared::Custom(custom) = p {
            declared.get_or_insert_with(HashMap::new).entry(&custom.name).or_default().push((custom, st));
        }
    }
    let Some(declared) = declared else {
        return (base, HashMap::new(), reads);
    };
    let mut resolver = CustomResolver {
        base: &base,
        parent,
        registry,
        rule_registry,
        if_env,
        declared: &declared,
        spellings: HashMap::new(),
        track_text: base.has_spellings() || declared.values().flatten().any(|(c, _)| c.spelling.is_some()),
        graph: (!registry.is_empty() && declared.keys().any(|&k| registry.get(k).is_some()))
            .then(|| Box::new(UnitGraph { root: is_root, ..Default::default() })),
        attr,
        done: early.map(|e| e.parent_metrics.clone()).unwrap_or_default(),
        visiting: Vec::new(),
        cyclic: Vec::new(),
        visited_this_root: Vec::new(),
    };
    if resolver.graph.is_some() {
        for &name in declared.keys() {
            resolver.visited_this_root.clear();
            resolver.resolve(name);
        }
        let graph = resolver.graph.take().unwrap();
        reads.current_color = graph.current_color;
        reads.font_relative = !graph.font.is_empty();
        reads.line_relative = !graph.line.is_empty();
        reads.line_substitution = metrics[1].is_some();
        let mut invalid = HashSet::<String>::new();
        for (index, metric) in metrics.into_iter().enumerate() {
            let Some((tokens, stage)) = metric else { continue };
            let id = METRICS[index];
            if early.is_some() && !matches!(id, P::FontSize | P::LineHeight) { continue; }
            let units = if id == P::LineHeight { &graph.line } else { &graph.font };
            if units.is_empty() { continue; }
            let mut used = Vec::new();
            let get_attr = |n: &str| attr(stage, n);
            let env = if_env.for_rule(stage.context, rule_registry(stage));
            let mut ctx = SubstCtx { attr: &get_attr, attr_stack: Vec::new(), if_env: Some(env) };
            let _ = ctx.substitute(tokens, &mut |n| {
                used.push(n.to_owned());
                resolver.resolve(n)
            }, 0);
            // Properties and Values API §2.7.1 adds unit dependencies for
            // <length> and <length-percentage> registrations. A number can
            // also use font units in a calculation without creating this edge.
            let size_or_line = matches!(id, P::FontSize | P::LineHeight);
            let cycle = graph.cycles(&used, |name| {
                if !units.contains(name) { return false; }
                if size_or_line && registry.get(name).is_some_and(|rule| matches!(&rule.syntax, Syntax::Typed(alts)
                    if alts.iter().any(|(ty, _)| matches!(ty, SyntaxType::Length | SyntaxType::LengthPercentage))))
                {
                    return true;
                }
                if !invalid.contains(name) {
                    reads.parent_metrics.insert(name.to_owned(), resolver.resolve(name));
                }
                false
            });
            if cycle.is_empty() { continue; }
            if id == P::FontSize { reads.font_cycle = true } else { reads.line_cycle = true }
            invalid.extend(cycle.into_iter().map(str::to_owned));
        }
        if !invalid.is_empty() {
            // Registered properties compute as unset. Unregistered intermediates
            // become guaranteed-invalid so references outside the cycle can fall back.
            resolver.done = early.map(|e| e.parent_metrics.clone()).unwrap_or_default();
            resolver.spellings.clear();
            resolver.cyclic.clear();
            for name in invalid {
                let value = registry.get(&name).and_then(|_| base.get(&name)).cloned().map(|v| (v, None));
                resolver.done.insert(name, value);
            }
        }
    }
    // Only the declared names change: they go over `base` as one layer (or into it, when
    // `base` is this element's own registered-property layer), never into a copy of it. A
    // value equal to the one below keeps the `Arc` below, and a delta that changes nothing
    // shares `base` itself.
    let mut delta: Vec<(Arc<str>, Option<Arc<Vec<Token>>>)> = Vec::with_capacity(declared.len());
    let mut taint_map: TaintMap = HashMap::new();
    for &name in declared.keys() {
        resolver.visited_this_root.clear();
        let resolved = resolver.resolve(name);
        match &resolved {
            Some((_, Some(t))) => {
                taint_map.insert(name.to_owned(), t.clone());
            }
            // An untainted value equal to a tainted inherited one ends up sharing the parent's
            // `Arc`, which reads as inherited (and so tainted): record it as untainted here.
            Some((v, None)) if parent_taint.iter().any(|n| n == name)
                && parent.get(name).is_some_and(|p| !Arc::ptr_eq(p, v) && **p == **v) => {
                taint_map.insert(name.to_owned(), Arc::new(vec![false; v.len()]));
            }
            _ => {}
        }
        delta.push((Arc::from(name), resolved.map(|(v, _)| v)));
    }
    let spellings = resolver.spellings;
    (CustomProperties::with_spellings(base, delta, spellings), taint_map, reads)
}

type Declarations<'a> = HashMap<&'a str, Vec<(&'a CustomDecl, Stage)>>;

struct CustomResolver<'a, 'r, F: Fn(Stage, &str) -> Option<String>> {
    base: &'a CustomProperties,
    parent: &'a CustomProperties,
    registry: &'a Registry,
    rule_registry: &'a dyn Fn(Stage) -> &'r Registry,
    if_env: crate::if_fn::IfEnv<'a>,
    declared: &'a Declarations<'a>,
    spellings: crate::custom_props::Spellings,
    track_text: bool,
    attr: &'a F,
    graph: Option<Box<UnitGraph<'a>>>,
    done: HashMap<String, Option<ResolvedVar>>,
    visiting: Vec<&'a str>,
    cyclic: Vec<&'a str>,
    visited_this_root: Vec<&'a str>,
}

impl<'a, F: Fn(Stage, &str) -> Option<String>> CustomResolver<'a, '_, F> {
    fn resolve(&mut self, name: &str) -> Option<ResolvedVar> {
        if let Some(at) = self.visiting.iter().position(|&n| n == name) {
            for &n in &self.visiting[at..] {
                if !self.cyclic.contains(&n) { self.cyclic.push(n); }
            }
            return None;
        }
        let cached = self.done.get(name);
        if let Some(r) = cached {
            // Re-explore a previously cyclic node at most once per top-level root so overlapping
            // or deeper secondary cycles back to an ancestor in the active stack are still discovered.
            let reexplore = r.is_none() && !self.visiting.is_empty()
                && self.cyclic.contains(&name) && !self.visited_this_root.contains(&name);
            if !reexplore { return r.clone(); }
        }
        let Some((&name, entries)) = self.declared.get_key_value(name) else {
            return self.base.get(name).cloned().map(|v| (v, None));
        };
        if cached.is_some() { self.visited_this_root.push(name); }
        let result = self.resolve_at(name, entries.len() - 1, None);
        if self.track_text {
            if let Some((v, _)) = &result {
                if self.parent.get(name).is_some_and(|p| Arc::ptr_eq(v, p)) {
                    if let Some(text) = self.parent.spelling(name) {
                        self.spellings.insert(name.into(), text.clone());
                    }
                }
            } else {
                self.spellings.remove(name);
            }
        }
        if self.visiting.is_empty() || result.is_some() || self.cyclic.is_empty() || self.cyclic.contains(&name) {
            self.done.insert(name.to_string(), result.clone());
        }
        result
    }

    fn resolve_wide(
        &mut self,
        name: &str,
        tokens: &[Token],
        st: Stage,
        idx: usize,
        imp_rev_rule: Option<Stage>,
    ) -> Option<Option<ResolvedVar>> {
        use crate::prepared_fast::CssWideKeyword as Wide;
        let keyword = Wide::from_word(comp_ident(trim(tokens))?)?;
        let initial = || self.registry.get(name).and_then(|rule| rule.initial.clone()).map(|v| (v, None));
        Some(match keyword {
            Wide::Initial => initial(),
            Wide::Inherit => self.parent.get(name).cloned().map(|v| (v, None)).or_else(initial),
            Wide::Unset => self.base.get(name).cloned().map(|v| (v, None)),
            _ => self.resolve_revert(name, st, idx, keyword.revert_kind()?, imp_rev_rule),
        })
    }

    fn resolve_revert(
        &mut self,
        name: &str,
        st: Stage,
        idx: usize,
        kind: RevertKind,
        imp_rev_rule: Option<Stage>,
    ) -> Option<ResolvedVar> {
        // CSS Cascade 5 (w3c/csswg-drafts#13916): cycle between `revert-rule !important`
        // in an earlier layer and normal `revert-layer` in a higher layer resolves to `unset`.
        if kind == RevertKind::Layer && !st.important {
            if let Some(ir) = imp_rev_rule {
                if ir.origin == st.origin && ir.context == st.context && st.layer_rank > ir.layer_rank {
                    return self.base.get(name).cloned().map(|v| (v, None));
                }
            }
        }
        let next_ir = if kind == RevertKind::Rule && st.important {
            Some(match imp_rev_rule {
                Some(ir) if ir.origin == st.origin && ir.context == st.context && ir.layer_rank < st.layer_rank => ir,
                _ => st,
            })
        } else {
            imp_rev_rule
        };
        let entries = &self.declared[name];
        let prev = (0..idx).rev().find(|&j| !st.reverts(entries[j].1, kind));
        match prev {
            Some(j) => self.resolve_at(name, j, next_ir),
            None => self.base.get(name).cloned().map(|v| (v, None)),
        }
    }

    fn resolve_at(&mut self, name: &str, idx: usize, imp_rev_rule: Option<Stage>) -> Option<ResolvedVar> {
        let (custom, st) = self.declared[name][idx];
        let rule = self.registry.get(name);
        let mut raw = if rule.is_some() { &custom.canonical }
            else { custom.specified.as_ref().unwrap_or(&custom.canonical) }.clone();
        let _counts = st.part_tree_counts();
        if rule.is_some() && crate::random_fn::contains_random(&raw) {
            crate::random_fn::canonicalize_random(name, Arc::make_mut(&mut raw));
        }
        let _scope = crate::random_fn::scope_for(name, &raw);
        if let Some(res) = self.resolve_wide(name, &raw, st, idx, imp_rev_rule) {
            return res;
        }
        let result = if contains_subst(&raw) {
            self.visiting.push(&custom.name);
            let attr = self.attr;
            let get_attr = |name: &str| attr(st, name);
            let mut sctx = SubstCtx {
                attr: &get_attr,
                attr_stack: Vec::new(),
                if_env: Some(self.if_env.for_rule(st.context, (self.rule_registry)(st))),
            };
            let mut spans = Vec::new();
            let track = self.track_text && rule.is_none();
            let substituted = sctx.substitute_recording(&raw, &mut |n| {
                if let Some(graph) = &mut self.graph {
                    graph.reads.entry(&custom.name).or_default().push(n.to_owned());
                }
                self.resolve(n)
            }, 0, track.then_some(&mut spans));
            self.visiting.pop();
            if self.cyclic.contains(&name) {
                None
            } else if let Some(sub) = substituted {
                let taint = sub.iter().any(|(_, b)| *b)
                    .then(|| Arc::new(sub.iter().map(|(_, b)| *b).collect::<Vec<_>>()));
                let mut toks = sub.into_iter().map(|(token, _)| token).collect();
                if rule.is_some() {
                    crate::random_fn::canonicalize_random(name, &mut toks);
                }
                if let Some(res) = self.resolve_wide(name, &toks, st, idx, imp_rev_rule) {
                    return res;
                }
                let mut replacements = Vec::new();
                for (range, key) in spans {
                    let text = if self.declared.contains_key(key.as_str()) { self.spellings.get(key.as_str()) }
                        else { self.base.spelling(&key) };
                    if let Some(text) = text {
                        replacements.extend(text.iter().map(|(r, s)| {
                            (range.start + r.start..range.start + r.end, s.clone())
                        }));
                    }
                }
                if !replacements.is_empty() {
                    self.spellings.insert(name.into(), Arc::new(replacements));
                }
                Some((Arc::new(toks), taint))
            } else {
                None
            }
        } else {
            if let Some(text) = custom.spelling.as_ref().filter(|_| !raw.is_empty() && rule.is_none()) {
                self.spellings.insert(name.into(), Arc::new(vec![(0..raw.len(), text.clone())]));
            }
            Some((raw, None))
        };
        // An animated or transitioning value derived from `attr()` keeps its taint.
        let result = result.map(|(v, taint)| {
            if !st.important && extra_tainted(name) { let n = v.len(); (v, Some(Arc::new(vec![true; n]))) } else { (v, taint) }
        });
        match rule {
            Some(rule) => {
                let forbids_taint_url = matches!(&rule.syntax, Syntax::Typed(alts) if alts.iter().any(|(t, _)| *t == SyntaxType::Url));
                result
                    .filter(|(v, taint)| {
                        if forbids_taint_url && taint.as_deref().is_some_and(|t| t.iter().any(|&b| b)) {
                            return false;
                        }
                        matches_syntax(&rule.syntax, v)
                    })
                    .map(|(v, taint)| {
                        if rule.syntax != Syntax::Universal {
                            if let Some(graph) = &mut self.graph { graph.record(&custom.name, &v); }
                        }
                        let mut computed = crate::values_fn::compute_registered_tokens(
                            rule,
                            &v,
                            &self.if_env.length_ctx,
                            self.if_env.color,
                        );
                        if let Some(urls) = &custom.urls {
                            if matches!(&rule.syntax, Syntax::Typed(alts) if alts.iter().any(|(t, _)| matches!(t, SyntaxType::Url | SyntaxType::Image))) {
                                crate::parser::rebase_value(&mut computed, &mut |url| urls.get(url).cloned());
                            }
                        }
                        let taint = taint.map(|t| {
                            let any = t.iter().any(|&b| b);
                            Arc::new(vec![any; computed.len()])
                        });
                        (Arc::new(computed), taint)
                    })
                    .or_else(|| self.base.get(name).cloned().map(|v| (v, None)))
            }
            None => result,
        }
    }
}

/// Pass 2: substitutes `var()`, `env()`, and `attr()` in a regular property value,
/// enforcing `attr()`-taint URL restrictions.
pub(crate) fn substitute_property_tokens<F: Fn(&str) -> Option<String>>(
    tokens: &[Token],
    custom: &CustomProperties,
    taint_map: &TaintMap,
    if_env: crate::if_fn::IfEnv<'_>,
    attr: &F,
) -> Option<Vec<Token>> {
    let mut tokens = substitute_tokens(tokens, custom, taint_map, if_env, attr)?;
    tokens.dedup_by(|a, b| *a == Token::Whitespace && *b == Token::Whitespace);
    Some(tokens)
}

/// Substitute without collapsing whitespace, which is significant when a
/// style query compares unregistered custom properties.
pub(crate) fn substitute_tokens<F: Fn(&str) -> Option<String>>(
    tokens: &[Token],
    custom: &CustomProperties,
    taint_map: &TaintMap,
    if_env: crate::if_fn::IfEnv<'_>,
    attr: &F,
) -> Option<Vec<Token>> {
    let mut sctx = SubstCtx { attr, attr_stack: Vec::new(), if_env: Some(if_env) };
    let tagged = sctx.substitute(
        tokens,
        &mut |n| {
            custom.get(n).cloned().map(|v| (v, taint_map.get(n).cloned()))
        },
        0,
    )?;
    if !check_attr_taint(&tagged) {
        return None;
    }
    Some(untag(tagged).0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn substitution_tracks_dependencies_after_failure_and_limits_fallbacks() {
        let mut ctx = SubstCtx { attr: &|_| None, attr_stack: Vec::new(), if_env: None };
        let mut names = Vec::new();
        let input = tokenize("VAR(--missing) attr(test, var(--skip)) var(--seen, var(--skip))");
        let value = ctx.substitute(&input, &mut |name| {
            names.push(name.to_string());
            None
        }, 0);
        assert!(value.is_none());
        assert_eq!(names, ["--missing", "--seen"]);
    }

    #[test]
    fn fallback_taint_and_failed_names_follow_the_function_grammar() {
        let attr = |_: &str| Some("--missing".to_owned());
        let mut ctx = SubstCtx { attr: &attr, attr_stack: Vec::new(), if_env: None };
        for kind in ["var", "inherit", "env"] {
            let input = tokenize(&format!("{kind}(ident(attr(key)), red)"));
            let out = ctx.substitute(&input, &mut |_| None, 0).unwrap();
            assert_eq!(out, [(Token::Ident("red".into()), true)], "{kind}");
        }
        for kind in ["var", "attr", "inherit", "env"] {
            let input = tokenize(&format!("{kind}(var(--missing), blue)"));
            let out = ctx.substitute(&input, &mut |_| None, 0);
            let expected = matches!(kind, "var" | "attr").then(|| vec![(Token::Ident("blue".into()), false)]);
            assert_eq!(out, expected, "{kind}");
        }
    }

    #[test]
    fn nested_substitutions_keep_taint_and_selected_item() {
        let attr = |name: &str| (name == "x").then(|| "2EM".to_string());
        let mut ctx = SubstCtx { attr: &attr, attr_stack: Vec::new(), if_env: None };
        let input = tokenize("calc(random-item(fixed 0, {ATTR(x type(<length>))}, var(--unused)) + 1px)");
        assert!(valid_subst_calls(&input, true));
        let out = ctx.substitute(&input, &mut |_| panic!("unselected item"), 0).unwrap();
        assert_eq!(untag(out.clone()).0, tokenize("calc(2em + 1px)"));
        assert_eq!(out.iter().filter(|(_, taint)| *taint).count(), 1);
        assert!(out[1].1);
        let source = tokenize("image-set(src(attr(x)) 2x)");
        let out = ctx.substitute(&source, &mut |_| None, 0).unwrap();
        assert!(!check_attr_taint(&out));
    }
}
