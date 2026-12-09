#![forbid(unsafe_code)]
//! CSS Values 5 `attr()` and unified `var()`/`attr()` substitution with joint
//! cycle detection, `@property` syntax checks, and `attr()`-taint URL security.

use crate::registered::{matches_syntax, Registry, Syntax, SyntaxType};
use crate::scoping::{RevertKind, Stage};
use crate::shorthand::{trim, Prepared};
use crate::style::CustomProperties;
use crate::tokenizer::{block_end, tokenize, Token};
use crate::values::{comp_ident, unwrap_braces, valid_free_form};
use std::collections::HashMap;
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
    let tainted = tagged.iter().any(|(_, t)| *t);
    Some((untag(&tagged), tainted))
}

const MAX_DEPTH: usize = 32;
const MAX_TOKENS: usize = 65_536;

pub(crate) use crate::attr_ns::*;


/// Substitution context shared across custom properties and regular properties.
pub(crate) struct SubstCtx<'a, F: Fn(&str) -> Option<String>> {
    attr: &'a F,
    // Each active attribute value is marked if it participates in a cycle.
    attr_stack: Vec<(String, bool)>,
    pub(crate) if_env: Option<crate::if_fn::IfEnv<'a>>,
}

impl<'a, F: Fn(&str) -> Option<String>> SubstCtx<'a, F> {
    pub(crate) fn substitute(
        &mut self,
        tokens: &[Token],
        get_var: &mut dyn FnMut(&str) -> Option<(Arc<Vec<Token>>, Option<Arc<Vec<bool>>>)>,
        depth: usize,
    ) -> Option<Vec<Tagged>> {
        if depth > MAX_DEPTH {
            return None;
        }
        let mut out: Vec<Tagged> = Vec::with_capacity(tokens.len());
        let mut i = 0;
        let mut failed = false;
        while i < tokens.len() {
            if let Token::Function(name) = &tokens[i] {
                if name.eq_ignore_ascii_case("var") {
                    let end = block_end(tokens, i);
                    let args = &tokens[i + 1..end.min(tokens.len())];
                    i = (end + 1).min(tokens.len());
                    let sub = self.eval_var(args, get_var, depth, failed);
                    match sub {
                        Some(v) => {
                            if !failed {
                                if out.len() + v.len() > MAX_TOKENS { return None; }
                                out.extend(v);
                            }
                        }
                        None => failed = true,
                    }
                    continue;
                }
                if name.eq_ignore_ascii_case("env") {
                    let end = block_end(tokens, i);
                    let args = &tokens[i + 1..end.min(tokens.len())];
                    i = (end + 1).min(tokens.len());
                    if !failed {
                        match self.eval_env(args, get_var, depth) {
                            Some(v) => {
                                if out.len() + v.len() > MAX_TOKENS { return None; }
                                out.extend(v);
                            }
                            None => failed = true,
                        }
                    }
                    continue;
                }
                if name.eq_ignore_ascii_case("attr") {
                    let end = block_end(tokens, i);
                    let args = &tokens[i + 1..end.min(tokens.len())];
                    i = (end + 1).min(tokens.len());
                    if !failed {
                        match self.eval_attr(args, get_var, depth) {
                            Some(v) => {
                                if out.len() + v.len() > MAX_TOKENS { return None; }
                                out.extend(v);
                            }
                            None => failed = true,
                        }
                    }
                    continue;
                }
                if name.eq_ignore_ascii_case("if") {
                    let end = block_end(tokens, i);
                    let args = &tokens[i + 1..end.min(tokens.len())];
                    i = (end + 1).min(tokens.len());
                    if !failed {
                        match crate::if_fn::eval_if(self, args, get_var, depth) {
                            Some(v) => {
                                if out.len() + v.len() > MAX_TOKENS { return None; }
                                out.extend(v);
                            }
                            None => failed = true,
                        }
                    }
                    continue;
                }
                if name.eq_ignore_ascii_case("inherit") {
                    let end = block_end(tokens, i);
                    let args = &tokens[i + 1..end.min(tokens.len())];
                    i = (end + 1).min(tokens.len());
                    if !failed {
                        match crate::values_fn::eval_inherit(self, args, get_var, depth) {
                            Some(v) => {
                                if out.len() + v.len() > MAX_TOKENS { return None; }
                                out.extend(v);
                            }
                            None => failed = true,
                        }
                    }
                    continue;
                }
                if name.eq_ignore_ascii_case("random-item") {
                    let end = block_end(tokens, i);
                    let args = &tokens[i + 1..end.min(tokens.len())];
                    i = (end + 1).min(tokens.len());
                    if !failed {
                        match self.eval_random_item(args, get_var, depth) {
                            Some(v) => {
                                if out.len() + v.len() > MAX_TOKENS { return None; }
                                out.extend(v);
                            }
                            None => failed = true,
                        }
                    }
                    continue;
                }
                if name.eq_ignore_ascii_case("ident") {
                    let end = block_end(tokens, i);
                    let args = &tokens[i + 1..end.min(tokens.len())];
                    i = (end + 1).min(tokens.len());
                    if !failed {
                        match crate::values_fn::eval_ident(self, args, get_var, depth) {
                            Some(v) => {
                                if out.len() + v.len() > MAX_TOKENS { return None; }
                                out.extend(v);
                            }
                            None => failed = true,
                        }
                    }
                    continue;
                }
            }
            if !failed {
                out.push((tokens[i].clone(), false));
            }
            i += 1;
        }
        (!failed).then_some(out)
    }

    /// `random-item(<random-key>, items…)`: substitutes the key, picks one item
    /// by the key's base value, then substitutes only that item.
    fn eval_random_item(
        &mut self,
        args: &[Token],
        get_var: &mut dyn FnMut(&str) -> Option<(Arc<Vec<Token>>, Option<Arc<Vec<bool>>>)>,
        depth: usize,
    ) -> Option<Vec<Tagged>> {
        let (key, items) = crate::random_fn::split_item_args(args)?;
        let key = untag(&self.substitute(key, get_var, depth + 1)?);
        let element = crate::values::unit_extras().random_element;
        let item = trim(items[crate::random_fn::pick_item(&key, items.len(), args, element)?]);
        if item.is_empty() {
            return None;
        }
        self.substitute(item, get_var, depth + 1)
    }

    fn eval_var(
        &mut self,
        args: &[Token],
        get_var: &mut dyn FnMut(&str) -> Option<(Arc<Vec<Token>>, Option<Arc<Vec<bool>>>)>,
        depth: usize,
        skip_fallback: bool,
    ) -> Option<Vec<Tagged>> {
        let (head, fallback) = split_attr_args(args, false)?;
        if let Some(fb) = fallback {
            if !valid_free_form(fb, true, false) {
                return None;
            }
        }
        let head = trim(head);
        let head_sub = if contains_subst(head) {
            self.substitute(head, get_var, depth + 1)
        } else {
            Some(head.iter().map(|t| (t.clone(), false)).collect())
        };
        let head_tainted = head_sub.as_ref().is_some_and(|v| v.iter().any(|(_, t)| *t));
        let valid_name_owned = head_sub.as_ref().and_then(|sub| {
            let untagged = untag(sub);
            match trim(unwrap_braces(&untagged)) {
                [Token::Ident(s)] if s.starts_with("--") && s.len() > 2 => Some(s.clone()),
                _ => None,
            }
        });
        if let Some(var_name) = valid_name_owned.as_deref() {
            if let Some((val, taint)) = get_var(var_name) {
                if skip_fallback {
                    return None;
                }
                if !contains_subst(&val) {
                    let mut res = tag_slice(&val, taint.as_deref().map(Vec::as_slice));
                    if head_tainted {
                        for (_, t) in &mut res { *t = true; }
                    }
                    return Some(res);
                }
                let mut sub = self.substitute(&val, get_var, depth + 1)?;
                if head_tainted || taint.as_deref().is_some_and(|v| v.iter().any(|&b| b)) {
                    for (_, t) in &mut sub { *t = true; }
                }
                return Some(sub);
            }
        }
        if skip_fallback {
            return None;
        }
        let fb = fallback?;
        let fb = unwrap_braces(trim(fb));
        let mut res = self.substitute(fb, get_var, depth + 1)?;
        if head_tainted {
            for (_, t) in &mut res { *t = true; }
        }
        Some(res)
    }

    fn eval_env(
        &mut self,
        args: &[Token],
        get_var: &mut dyn FnMut(&str) -> Option<(Arc<Vec<Token>>, Option<Arc<Vec<bool>>>)>,
        depth: usize,
    ) -> Option<Vec<Tagged>> {
        let (name, indexed, fallback) = crate::values::reference(args)?;
        if !indexed {
            if let Some(tok) = crate::values::env_value(name) {
                return Some(vec![(tok, false)]);
            }
        }
        let fb = fallback?;
        self.substitute(trim(fb), get_var, depth + 1)
    }

    fn eval_attr(
        &mut self,
        args: &[Token],
        get_var: &mut dyn FnMut(&str) -> Option<(Arc<Vec<Token>>, Option<Arc<Vec<bool>>>)>,
        depth: usize,
    ) -> Option<Vec<Tagged>> {
        let (head, fallback) = split_attr_args(args, false)?;
        if let Some(fb) = fallback {
            if !valid_free_form(fb, true, false) {
                return None;
            }
        }
        let head_sub = if contains_subst(head) {
            self.substitute(head, get_var, depth + 1).map(|v| untag(&v))
        } else {
            Some(head.to_vec())
        };
        let Some((attr_name, attr_type)) = head_sub.as_deref().and_then(parse_attr_head) else {
            let fb = fallback?;
            return self.substitute(unwrap_braces(trim(fb)), get_var, depth + 1);
        };

        if let Some(at) = self.attr_stack.iter().position(|(name, _)| name == &attr_name) {
            for (_, cyclic) in &mut self.attr_stack[at..] { *cyclic = true; }
            return None;
        }
        if let Some(raw_val) = (self.attr)(&attr_name) {
            match attr_type {
                AttrType::LegacyString | AttrType::RawString => {
                    return Some(vec![(Token::String(raw_val), true)]);
                }
                AttrType::Number => {
                    let toks = tokenize(&raw_val);
                    if let [Token::Number { value, is_integer, has_sign }] = trim(&toks) {
                        return Some(vec![(Token::Number { value: *value, is_integer: *is_integer, has_sign: *has_sign }, true)]);
                    }
                }
                AttrType::Percent => {
                    let toks = tokenize(&raw_val);
                    if let [Token::Number { value, .. }] = trim(&toks) {
                        return Some(vec![(Token::Percentage(*value), true)]);
                    }
                }
                AttrType::Unit(ref unit) => {
                    let toks = tokenize(&raw_val);
                    if let [Token::Number { value, is_integer, has_sign }] = trim(&toks) {
                        return Some(vec![(Token::Dimension { value: *value, unit: unit.clone(), is_integer: *is_integer, has_sign: *has_sign }, true)]);
                    }
                }
                AttrType::Syntax(ref syn) => {
                    let mut toks = tokenize(&raw_val);
                    crate::random_fn::canonicalize_early(&mut toks);
                    let sub_toks = if contains_subst(&toks) {
                        self.attr_stack.push((attr_name, false));
                        let s = self.substitute(&toks, get_var, depth + 1).map(|v| untag(&v));
                        let (_, cyclic) = self.attr_stack.pop()?;
                        if cyclic { None } else { s }
                    } else {
                        Some(toks)
                    };
                    if let Some(sub_toks) = sub_toks {
                        let t = trim(&sub_toks);
                        if matches_attr_syntax(&syn, t) {
                            let res: Vec<Tagged> = if t.is_empty() {
                                vec![(Token::Whitespace, true)]
                            } else {
                                let norm = !matches!(syn, AttrSyntax::Universal);
                                t.iter()
                                    .map(|tok| {
                                        let tok = if norm {
                                            match tok {
                                                Token::Dimension { value, unit, is_integer, has_sign } => Token::Dimension {
                                                    value: *value,
                                                    unit: unit.to_ascii_lowercase(),
                                                    is_integer: *is_integer,
                                                    has_sign: *has_sign,
                                                },
                                                other => other.clone(),
                                            }
                                        } else {
                                            tok.clone()
                                        };
                                        (tok, true)
                                    })
                                    .collect()
                            };
                            return Some(res);
                        }
                    }
                }
            }
        }
        // Missing attribute or failed parse: use fallback, or `""` for raw-string without fallback.
        if let Some(fb) = fallback {
            let fb = unwrap_braces(trim(fb));
            return self.substitute(fb, get_var, depth + 1);
        }
        if matches!(attr_type, AttrType::LegacyString) {
            return Some(vec![(Token::String(String::new()), true)]);
        }
        None
    }
}

/// Pass 1: resolves custom properties with unified `var()` and `attr()` substitution,
/// joint cycle detection, `@property` syntax checks, and per-token `attr()`-taint tracking.
pub(crate) fn resolve_custom_properties<'a, F: Fn(Stage, &str) -> Option<String>>(
    seq: impl Iterator<Item = (&'a Prepared, Stage)>,
    parent: &Arc<CustomProperties>,
    registry: &Registry,
    if_env: crate::if_fn::IfEnv<'_>,
    attr: &F,
    parent_taint: &[String],
) -> (Arc<CustomProperties>, TaintMap) {
    let base = registry.base(parent);
    let mut declared: Option<HashMap<String, Vec<(Arc<Vec<Token>>, Stage)>>> = None;
    for (p, st) in seq {
        if let Prepared::Custom(custom) = p {
            let (name, canonical, specified) = (&custom.name, &custom.canonical, &custom.specified);
            let tokens = if registry.get(name).is_none() {
                specified.as_ref().unwrap_or(canonical)
            } else { canonical };
            declared
                .get_or_insert_with(HashMap::new)
                .entry(name.clone())
                .or_default()
                .push((tokens.clone(), st));
        }
    }
    let Some(declared) = declared else {
        return (base, HashMap::new());
    };
    let mut resolver = CustomResolver {
        base: &base,
        parent,
        registry,
        if_env,
        declared: &declared,
        attr,
        done: HashMap::new(),
        visiting: Vec::new(),
        cyclic: Vec::new(),
        visited_this_root: Vec::new(),
    };
    // Only the declared names change: they go over `base` as one layer (or into it, when
    // `base` is this element's own registered-property layer), never into a copy of it. A
    // value equal to the one below keeps the `Arc` below, and a delta that changes nothing
    // shares `base` itself.
    let mut delta: Vec<(Arc<str>, Option<Arc<Vec<Token>>>)> = Vec::with_capacity(declared.len());
    let mut taint_map: TaintMap = HashMap::new();
    for name in declared.keys() {
        resolver.visited_this_root.clear();
        let resolved = resolver.resolve(name);
        match &resolved {
            Some((_, Some(t))) => {
                taint_map.insert(name.clone(), t.clone());
            }
            // An untainted value equal to a tainted inherited one ends up sharing the parent's
            // `Arc`, which reads as inherited (and so tainted): record it as untainted here.
            Some((v, None)) if parent_taint.iter().any(|n| n == name)
                && parent.get(name).is_some_and(|p| !Arc::ptr_eq(p, v) && **p == **v) => {
                taint_map.insert(name.clone(), Arc::new(vec![false; v.len()]));
            }
            _ => {}
        }
        delta.push((Arc::from(name.as_str()), resolved.map(|(v, _)| v)));
    }
    (CustomProperties::with_delta(base, delta), taint_map)
}

type ResolvedVar = (Arc<Vec<Token>>, Option<Arc<Vec<bool>>>);

struct CustomResolver<'a, F: Fn(Stage, &str) -> Option<String>> {
    base: &'a CustomProperties,
    parent: &'a CustomProperties,
    registry: &'a Registry,
    if_env: crate::if_fn::IfEnv<'a>,
    declared: &'a HashMap<String, Vec<(Arc<Vec<Token>>, Stage)>>,
    attr: &'a F,
    done: HashMap<String, Option<ResolvedVar>>,
    visiting: Vec<String>,
    cyclic: Vec<String>,
    visited_this_root: Vec<String>,
}

impl<'a, F: Fn(Stage, &str) -> Option<String>> CustomResolver<'a, F> {
    fn resolve(&mut self, name: &str) -> Option<ResolvedVar> {
        if let Some(at) = self.visiting.iter().position(|n| n == name) {
            let on_cycle: Vec<String> = self.visiting[at..].to_vec();
            for n in on_cycle {
                if !self.cyclic.contains(&n) {
                    self.cyclic.push(n);
                }
            }
            return None;
        }
        if let Some(r) = self.done.get(name) {
            // Re-explore a previously cyclic node at most once per top-level root so overlapping
            // or deeper secondary cycles back to an ancestor in `visiting` are still discovered.
            let should_reexplore = r.is_none()
                && !self.visiting.is_empty()
                && self.cyclic.iter().any(|c| c == name)
                && !self.visited_this_root.iter().any(|v| v == name);
            if !should_reexplore {
                return r.clone();
            }
            self.visited_this_root.push(name.to_string());
        }
        let Some(entries) = self.declared.get(name).filter(|v| !v.is_empty()) else {
            return self.base.get(name).cloned().map(|v| (v, None));
        };
        let result = self.resolve_at(name, entries.len() - 1, None);
        if self.visiting.is_empty() || result.is_some() || self.cyclic.is_empty() || self.cyclic.iter().any(|c| c == name) {
            self.done.insert(name.to_string(), result.clone());
        }
        result
    }

    fn resolve_wide(
        &mut self,
        name: &str,
        word: &str,
        st: Stage,
        idx: usize,
        imp_rev_rule: Option<Stage>,
    ) -> Option<Option<ResolvedVar>> {
        let initial = || self.registry.get(name).and_then(|rule| rule.initial.clone()).map(|v| (v, None));
        match word.to_ascii_lowercase().as_str() {
            "initial" => Some(initial()),
            "inherit" => Some(self.parent.get(name).cloned().map(|v| (v, None)).or_else(initial)),
            "unset" => Some(self.base.get(name).cloned().map(|v| (v, None))),
            "revert" => Some(self.resolve_revert(name, st, idx, RevertKind::Origin, imp_rev_rule)),
            "revert-layer" => Some(self.resolve_revert(name, st, idx, RevertKind::Layer, imp_rev_rule)),
            "revert-rule" => Some(self.resolve_revert(name, st, idx, RevertKind::Rule, imp_rev_rule)),
            _ => None,
        }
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
        let (mut raw, st) = self.declared[name][idx].clone();
        let _counts = st.part_tree_counts();
        if self.registry.get(name).is_some() {
            crate::random_fn::canonicalize_random(name, Arc::make_mut(&mut raw));
        }
        let _scope = crate::random_fn::scope_for(name, &raw);
        if let Some(word) = comp_ident(trim(&raw)) {
            if let Some(res) = self.resolve_wide(name, word, st, idx, imp_rev_rule) {
                return res;
            }
        }
        if let Some(at) = self.visiting.iter().position(|n| n == name) {
            let on_cycle: Vec<String> = self.visiting[at..].to_vec();
            for n in on_cycle {
                if !self.cyclic.contains(&n) {
                    self.cyclic.push(n);
                }
            }
            return None;
        }
        let result = if contains_subst(&raw) {
            self.visiting.push(name.to_string());
            let attr = self.attr;
            let get_attr = |name: &str| attr(st, name);
            let mut sctx = SubstCtx {
                attr: &get_attr,
                attr_stack: Vec::new(),
                if_env: Some(self.if_env),
            };
            let substituted = sctx.substitute(&raw, &mut |n| self.resolve(n), 0);
            self.visiting.pop();
            if self.cyclic.iter().any(|n| n == name) {
                None
            } else if let Some(sub) = substituted {
                let toks: Vec<Token> = sub.iter().map(|(t, _)| t.clone()).collect();
                if let Some(word) = comp_ident(trim(&toks)) {
                    if let Some(res) = self.resolve_wide(name, word, st, idx, imp_rev_rule) {
                        return res;
                    }
                }
                let taint_vec: Vec<bool> = sub.iter().map(|(_, b)| *b).collect();
                let taint = taint_vec.iter().any(|&b| b).then(|| Arc::new(taint_vec));
                Some((Arc::new(toks), taint))
            } else {
                None
            }
        } else {
            Some((raw, None))
        };
        // An animated or transitioning value derived from `attr()` keeps its taint.
        let result = result.map(|(v, taint)| {
            if !st.important && extra_tainted(name) { let n = v.len(); (v, Some(Arc::new(vec![true; n]))) } else { (v, taint) }
        });
        match self.registry.get(name) {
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
                        let computed = crate::values_fn::compute_registered_tokens(
                            rule,
                            &v,
                            &self.if_env.length_ctx,
                            self.if_env.color_dark_mode,
                        );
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
    substitute_excluding_cycles(tokens, custom, taint_map, if_env, attr, &[])
}

/// A registered length can depend on the very font-size being computed.
/// Track only variable lookups actually performed during substitution.
pub(crate) fn substitute_excluding_cycles<F: Fn(&str) -> Option<String>>(
    tokens: &[Token],
    custom: &CustomProperties,
    taint_map: &TaintMap,
    if_env: crate::if_fn::IfEnv<'_>,
    attr: &F,
    cyclic_vars: &[&str],
) -> Option<Vec<Token>> {
    let mut cyclic = false;
    let mut sctx = SubstCtx { attr, attr_stack: Vec::new(), if_env: Some(if_env) };
    let tagged = sctx.substitute(
        tokens,
        &mut |n| {
            cyclic |= cyclic_vars.contains(&n);
            custom.get(n).cloned().map(|v| (v, taint_map.get(n).cloned()))
        },
        0,
    )?;
    if cyclic || !check_attr_taint(&tagged) {
        return None;
    }
    let mut tokens = untag(&tagged);
    tokens.dedup_by(|a, b| *a == Token::Whitespace && *b == Token::Whitespace);
    Some(tokens)
}
