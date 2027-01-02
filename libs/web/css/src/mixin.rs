#![forbid(unsafe_code)]
//! Mixin definitions and lexical bindings for nested style rules.
//! Declarations are parsed before substitution. An argument can never introduce
//! another declaration, selector or priority into the applying rule.

use crate::function::{split_args, valid_call_args, FunctionParameter, FunctionSignature, Param};
use crate::parser::{block_items, items, trim_ws, Declaration, List};
use crate::registered::{PropertyRule, Syntax};
use crate::tokenizer::{block_end, Token};
use crate::values::comp_ident;
use makepad_compact_str::CompactStr;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// A definition may outlive its source sheet's parser, e.g. when applied by
/// another sheet, an adopted stylesheet or a descendant shadow tree.
#[derive(Debug)]
pub(crate) struct Export {
    params: Vec<Param>,
    body: Vec<Token>,
}

pub(crate) type Exports = HashMap<String, Arc<Export>>;

#[derive(Clone, Copy)]
pub(crate) enum Context<'a> {
    Plain,
    Private,
    Expand(&'a Exports, &'a [Declaration]),
}

fn signature(head: &[Token]) -> Option<(&str, Vec<Param>)> {
    let head = trim_ws(head);
    let (name, _) = call(head)?;
    let params = if head.len() == 1 { Vec::new() } else { FunctionSignature::parse(head)?.bind()?.0 };
    Some((name, params))
}

pub(crate) fn export(head: &[Token], body: &[Token]) -> Option<(String, Arc<Export>)> {
    let (name, params) = signature(head)?;
    Some((name.into(), Arc::new(Export { params, body: body.to_vec() })))
}

pub(crate) fn call(tokens: &[Token]) -> Option<(&str, &[Token])> {
    match trim_ws(tokens) {
        [Token::Ident(name)] if name.starts_with("--") && name.len() > 2 => Some((name, &[])),
        t @ [Token::Function(name), args @ .., Token::RightParen] if name.starts_with("--")
            && name.len() > 2 && block_end(t, 0) == t.len() - 1 => Some((name, args)),
        _ => None,
    }
}

/// Read the direct at-rules of a block without entering selectors or functions.
fn at_rules<'a>(tokens: &'a [Token], mut visit: impl FnMut(&str, &'a [Token], Option<&'a [Token]>)) {
    for item in items(tokens, List::Mixins) {
        if item.full.len() == item.head.len() { break; }
        if let [Token::AtKeyword(word), prelude @ ..] = item.head {
            visit(word, trim_ws(prelude), item.body);
        }
    }
}

// NUL cannot occur in a tokenized CSS identifier. Give every expansion of
// a private block its own names, then let the ordinary cascade resolve var(),
// cycles and inheritance. In particular a sibling does not inherit the value.
pub(crate) const PRIVATE: &str = "--\0";

fn new_scope() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone)]
enum Binding {
    Private(CompactStr),
    Argument(CompactStr),
}

#[derive(Clone, Default)]
pub(super) struct Bindings(HashMap<CompactStr, Binding>);

impl Bindings {
    fn key(&self, name: &str) -> Option<&CompactStr> {
        match self.0.get(name)? {
            Binding::Private(key) | Binding::Argument(key) => Some(key),
        }
    }

    /// Keep the var() call intact. The custom property resolver handles
    /// cycles, fallback, taint, and inheritance on the matching element.
    fn rewrite(&self, tokens: &mut [Token], outer: Option<&Self>) {
        let mut reference = false;
        for token in tokens {
            if reference {
                if *token == Token::Whitespace { continue }
                if let Token::Ident(name) = token {
                    if let Some(key) = self.key(name).or_else(|| outer?.key(name)) {
                        name.clone_from(key);
                    }
                }
            }
            reference = matches!(token, Token::Function(n) if n.eq_ignore_ascii_case("var"));
        }
    }
}

/// Inline types on private variables use the parameter grammar, but a
/// declaration always requires a colon and value.
pub(crate) fn private_declarations(body: &[Token]) -> impl Iterator<Item = (FunctionParameter<'_>, Syntax)> {
    block_items(body, true).filter_map(|(head, block)| {
        if block.is_some() { return None; }
        let mut field = FunctionParameter::parse(head)?;
        let syntax = field.checked_type()?;
        field.default = Some(crate::values::unwrap_braces(field.default?));
        Some((field, syntax))
    })
}

// Conditional groups share the enclosing rule's lexical scope. Even an
// inactive declaration shadows a public name, but only active values cascade.
fn private_names(block: &[Token], depth: usize, names: &mut Vec<(String, Syntax)>) {
    if depth >= crate::nesting::MAX_NEST_DEPTH { return }
    at_rules(block, |keyword, head, body| {
        let Some(body) = body else { return };
        if keyword.eq_ignore_ascii_case("private") && head.is_empty() {
            names.extend(private_declarations(body).map(|(field, syntax)| (field.name.to_owned(), syntax)));
        } else if ["media", "supports", "container", "layer"].iter().any(|k| keyword.eq_ignore_ascii_case(k)) {
            private_names(body, depth + 1, names);
        }
    });
}

pub(super) struct Frame<'a> {
    context: Context<'a>,
    active: Vec<&'a str>,
    vars: Bindings,
    /// Prepended to the first declaration block on the applying selector.
    pub(super) parameters: Vec<Declaration>,
    pub(super) parameter_types: Vec<PropertyRule>,
    contents: Option<(&'a [Token], Bindings)>,
    remaining: usize,
    pub(super) scope_groups: usize,
}

impl<'a> Frame<'a> {
    pub(super) fn unresolved(&self, head: &[Token]) -> bool {
        !matches!(self.context, Context::Expand(..)) && call(head).is_some()
    }

    pub(super) fn defer(&self, parent: &[Token], application: &[Token]) -> crate::parser::CssRule {
        let mut rule = crate::parser::StyleRule::marker("@apply", parent, application);
        // Defaults may reference a caller's private name even when it never
        // appears in the application. Carry the bindings, not their values.
        let mut bindings: Vec<_> = self.vars.0.iter().collect();
        bindings.sort_unstable_by_key(|(name, _)| *name);
        for (name, binding) in bindings {
            let Binding::Private(key) = binding else { continue };
            rule.declarations.push(Declaration {
                name: "@private".into(), value: vec![Token::Ident(name.clone()), Token::Ident(key.clone())],
                important: false, raw: None,
            });
        }
        rule.declarations.extend(crate::selector::namespace_preludes().into_iter().map(|value| Declaration {
            name: "@namespace".into(), value, important: false, raw: None,
        }));
        crate::parser::CssRule::Style(rule)
    }

    pub(super) fn new(context: Context<'a>) -> Self {
        let mut vars = Bindings::default();
        if let Context::Expand(_, captures) = context {
            for d in captures {
                if let ("@private", [Token::Ident(name), Token::Ident(key)]) = (d.name.as_str(), d.value.as_slice()) {
                    vars.0.insert(name.clone(), Binding::Private(key.clone()));
                }
            }
        }
        Self { context, scope_groups: 0, remaining: crate::attr::MAX_TOKENS, active: Vec::new(),
            vars, parameters: Vec::new(), parameter_types: Vec::new(), contents: None }
    }

    fn charge(&mut self, tokens: usize) -> Option<()> {
        let Some(left) = self.remaining.checked_sub(tokens) else {
            static WARN: std::sync::Once = std::sync::Once::new();
            WARN.call_once(|| eprintln!("CSS mixin expansion exceeds {} tokens", crate::attr::MAX_TOKENS));
            self.remaining = 0;
            return None;
        };
        self.remaining = left;
        Some(())
    }

    pub(super) fn enter(&mut self, head: &[Token], contents: Option<&'a [Token]>) -> Option<(&'a [Token], Frame<'a>)> {
        let Context::Expand(exports, _) = self.context else { return None };
        let (name, args) = call(head)?;
        let (key, def) = exports.get_key_value(name)?;
        if self.active.contains(&name) || !valid_call_args(args, true) { return None }
        let args = split_args(args);
        if args.len() > def.params.len() { return None }
        self.charge(def.body.len() + 1)?;
        let mut frame = Self::new(Context::Expand(exports, &[]));
        frame.contents = contents.map(|body| (body, self.vars.clone()));
        frame.active = self.active.clone();
        frame.active.push(key);
        // A nested call can read outer parameters. Private locals remain
        // lexical to the caller, including arguments and default expressions.
        frame.vars.0.extend(self.vars.0.iter().filter(|(_, b)| matches!(b, Binding::Argument(_)))
            .map(|(name, b)| (name.clone(), b.clone())));
        if !def.params.is_empty() {
            let scope = new_scope();
            for p in &def.params {
                frame.vars.0.insert(p.name.as_str().into(), Binding::Argument(format_args!("{PRIVATE}{scope}{}", p.name).into()));
            }
        }
        for (i, p) in def.params.iter().enumerate() {
            let arg = args.get(i).copied()
                .filter(|v| crate::attr::contains_subst(v) || crate::matches_syntax(&p.syntax, v));
            let value = if let Some(tokens) = arg {
                let mut value = tokens.to_vec();
                self.vars.rewrite(&mut value, None);
                value
            } else if let Some(default) = &p.default {
                if comp_ident(default).is_some_and(|w| w.eq_ignore_ascii_case("inherit") || w.eq_ignore_ascii_case("unset")) {
                    let name = self.vars.key(&p.name).map_or(p.name.as_str(), |key| key);
                    vec![Token::Function("var".into()), Token::Ident(name.into()), Token::RightParen]
                } else {
                    let mut value = default.clone();
                    frame.vars.rewrite(&mut value, Some(&self.vars));
                    value
                }
            } else {
                vec![Token::Ident("initial".into())]
            };
            self.charge(value.len() + 1)?;
            let name = frame.vars.key(&p.name)?.clone();
            // Typed arguments compute on the applying element before their
            // value is inherited by a nested selector. Untyped ones keep tokens.
            if p.syntax != Syntax::Universal {
                frame.parameter_types.push(PropertyRule {
                    name: name.to_string(), syntax: p.syntax.clone(), inherits: true, initial: None,
                });
            }
            frame.parameters.push(Declaration { name, value, important: false, raw: None });
        }
        frame.remaining = self.remaining;
        Some((&def.body, frame))
    }

    pub(super) fn leave(&mut self, frame: &Self) {
        self.remaining = frame.remaining;
    }

    pub(super) fn contents(&mut self, fallback: Option<&'a [Token]>, emit: impl FnOnce(&'a [Token], &mut Self)) {
        if self.active.is_empty() { return }
        if let Some((body, mut caller)) = self.contents.take() {
            if self.charge(body.len() + 1).is_some() {
                std::mem::swap(&mut self.vars, &mut caller);
                emit(body, self);
                std::mem::swap(&mut self.vars, &mut caller);
            }
            self.contents = Some((body, caller));
        } else if let Some(body) = fallback {
            emit(body, self);
        }
    }

    pub(super) fn restore(&mut self, saved: Option<Bindings>) {
        if let Some(vars) = saved { self.vars = vars; }
    }

    pub(super) fn private(&mut self, block: &[Token]) -> Option<Bindings> {
        if matches!(self.context, Context::Plain) { return None }
        let mut names = Vec::new();
        private_names(block, 0, &mut names);
        if names.is_empty() { return None }
        let saved = self.vars.clone();
        let scope = new_scope();
        for (name, syntax) in names {
            let key = format!("{PRIVATE}{scope}{name}");
            if syntax != Syntax::Universal {
                self.parameter_types.push(PropertyRule {
                    name: key.clone(), syntax, inherits: true, initial: None,
                });
            }
            self.vars.0.insert(name.into(), Binding::Private(key.into()));
        }
        Some(saved)
    }

    pub(super) fn emit_private(&self, body: &[Token], decls: &mut Vec<Declaration>) {
        for (field, _) in private_declarations(body) {
            if matches!(self.vars.0.get(field.name), Some(Binding::Private(_))) {
                let value = field.default.unwrap_or_default().to_vec();
                let mut d = Declaration { name: field.name.into(), value, important: false, raw: None };
                self.bind(&mut d);
                decls.push(d);
            }
        }
    }

    pub(super) fn bind(&self, d: &mut Declaration) {
        if self.vars.0.is_empty() { return }
        if let Some(Binding::Private(name)) = self.vars.0.get(d.name.as_str()) { d.name.clone_from(name); }
        if !crate::attr::contains_subst(&d.value) { return }
        self.vars.rewrite(&mut d.value, None);
        d.raw = None;
    }
}

#[cfg(test)]
mod tests {
    use crate::{parse_stylesheet, StyleEngine};
    use crate::ua::tests::{El, read};

    #[test]
    fn cross_sheet_application_keeps_its_order_and_private_scope() {
        let call = parse_stylesheet("div { width: 1px; @apply --size(7px); height: 9px; }");
        let definition = parse_stylesheet("
            @mixin --size(--w) {
                @private { --n: var(--w); }
                width: var(--n);
                height: 2px;
                @media all { & { order: 4; } }
            }");
        for sheets in [[call.clone(), definition.clone()], [definition, call]] {
            let mut engine = StyleEngine::new();
            for sheet in sheets { engine.add_author_stylesheet(sheet); }
            let div = engine.compute_style(El("div"), None, &[], Default::default());
            assert_eq!(read(&div, "width"), "7px");
            assert_eq!(read(&div, "height"), "9px");
            assert_eq!(read(&div, "order"), "4");
            assert_eq!(read(&div, "--n"), "");
        }
    }

    #[test]
    fn shared_application_binds_independently_in_each_tree() {
        let sheet = parse_stylesheet("div { @apply --size; }");
        for px in [10, 20] {
            let mut document = StyleEngine::new();
            document.add_author_stylesheet(parse_stylesheet(&format!("@mixin --size {{ width: {px}px; }}")));
            let mut shadow = StyleEngine::new();
            shadow.add_author_stylesheet(sheet.clone());
            shadow.adopt_registry(document.registry(), false);
            let div = shadow.compute_style(El("div"), None, &[], Default::default());
            assert_eq!(read(&div, "width"), format!("{px}px"));
        }
    }

    #[test]
    fn deferred_arguments_and_defaults_see_the_applying_private_scope() {
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet("
            div { @private { --width: 17px; } @apply --size; }
            p { @private { --width: 23px; } @apply --size(var(--width)); }"));
        engine.add_author_stylesheet(parse_stylesheet("
            @mixin --size(--w: var(--width)) {
                @private { --width: 31px; }
                width: var(--w); height: var(--width);
            }"));
        for (tag, width) in [("div", "17px"), ("p", "23px")] {
            let style = engine.compute_style(El(tag), None, &[], Default::default());
            assert_eq!(read(&style, "width"), width);
            assert_eq!(read(&style, "height"), "31px");
        }
    }

    #[test]
    fn deferred_applications_keep_the_selectors_namespace() {
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet("
            @namespace h 'http://www.w3.org/1999/xhtml'; @namespace 'urn:other';
            @mixin --size { width: 7px; }
            h|div { @apply --size; } div { @apply --height; }"));
        engine.add_author_stylesheet(parse_stylesheet("@mixin --height { height: 7px; }"));
        let div = engine.compute_style(El("div"), None, &[], Default::default());
        assert_eq!(read(&div, "width"), "7px");
        assert_eq!(read(&div, "height"), "auto");
    }

    #[test]
    fn a_previous_sheet_sets_the_layer_order_for_local_applications() {
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet("@layer low, high;"));
        engine.add_author_stylesheet(parse_stylesheet("
            @layer high { @mixin --size { width: 5px } }
            @layer low { @mixin --size { width: 10px } }
            div { @apply --size; }"));
        let div = engine.compute_style(El("div"), None, &[], Default::default());
        assert_eq!(read(&div, "width"), "5px");
    }

    #[test]
    fn mixin_definitions_follow_layer_order_and_supports() {
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet("
            @layer a, b;
            @layer b { @mixin --w { width: 20px; } }
            @layer a { @mixin --w { width: 30px; } }
            @layer { @mixin --h { height: 5px; } }
            @supports (width: 1px) { @mixin --h { height: 10px; } }
            @supports not (width: 1px) { @mixin --w { width: 40px; } }
            div { @apply --w; @apply --h; }
        "));
        let div = engine.compute_style(El("div"), None, &[], Default::default());
        assert_eq!(read(&div, "width"), "20px");
        assert_eq!(read(&div, "height"), "10px");
    }

    #[test]
    fn typed_parameters_inherit_computed_lengths() {
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet("
            @mixin --size(--w <length>, --h, --copy: var(--w)) {
                & > div { width: var(--w); height: var(--h); margin: var(--copy); }
            }
            html { font-size: 10px; @apply --size(2em, 2em); }
            div { font-size: 30px; }
        "));
        let parent = engine.compute_style(El("html"), None, &[], Default::default());
        let child = engine.compute_style(El("div"), Some(&parent), &[], Default::default());
        assert_eq!(read(&child, "width"), "20px");
        assert_eq!(read(&child, "height"), "60px");
        assert_eq!(read(&child, "margin-left"), "20px");
        assert_eq!(child.custom_properties.keys().count(), 0);
    }

    #[test]
    fn arguments_and_defaults_compute_before_inheritance() {
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet("
            @mixin --size(--w, --h: var(--w), --p <length>: 5px) {
                & > div { width: var(--w); height: var(--h); padding: var(--p); }
            }
            html { --input: 17px; @apply --size(var(--input), 23px, red); }
            div { --input: 31px; --w: 33px; }
        "));
        let parent = engine.compute_style(El("html"), None, &[], Default::default());
        let child = engine.compute_style(El("div"), Some(&parent), &[], Default::default());
        assert_eq!(read(&child, "width"), "17px");
        assert_eq!(read(&child, "height"), "23px");
        assert_eq!(read(&child, "padding-left"), "5px");
        assert_eq!(read(&parent, "--w"), "");
        assert_eq!(read(&child, "--w"), "33px");
        assert_eq!(child.custom_properties.keys().count(), 2);
    }

    #[test]
    fn parameter_dependencies_keep_their_lexical_scope() {
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet("
            @mixin --outer(--a, --b: var(--a)) { @apply --inner; }
            @mixin --inner(--a: inherit) { width: var(--a); height: var(--b); }
            @mixin --cycle(--x: var(--y), --y: var(--x)) { padding: var(--x, 7px); }
            div { --a: 30px; --x: 40px; @apply --outer(10px); @apply --cycle; }
        "));
        let div = engine.compute_style(El("div"), None, &[], Default::default());
        assert_eq!(read(&div, "width"), "10px");
        assert_eq!(read(&div, "height"), "10px");
        assert_eq!(read(&div, "padding-left"), "7px");
    }

    #[test]
    fn typed_private_lengths_compute_before_inheritance() {
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet("
            html { font-size: 15px; @private { --w <length>: 2em; --h: 2em; }
                & > div { font-size: 25px; width: var(--w); height: var(--h); } }"));
        let parent = engine.compute_style(El("html"), None, &[], Default::default());
        let child = engine.compute_style(El("div"), Some(&parent), &[], Default::default());
        assert_eq!(read(&child, "width"), "30px");
        assert_eq!(read(&child, "height"), "50px");
        assert_eq!(read(&child, "--w"), "");
    }

    #[test]
    fn conditional_private_names_shadow_even_when_inactive() {
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet("
            @mixin --size {
                width: var(--w); height: var(--h, 2px); padding: var(--p);
                @private { --w: 10px; }
                @media all { @supports (width: 1px) { @private { --w: 20px; --p: 9px; } } }
                @media not all { @private { --h: 50px; } }
                @private { --p: 8px; }
            }
            html { --h: 77px; --external: 4px; }
            @scope (html) { div {
                --literal: @private { --external: 1px; };
                margin: var(--external);
                @apply --size;
            } }
        "));
        let parent = engine.compute_style(El("html"), None, &[], Default::default());
        let child = engine.compute_style(El("div"), Some(&parent), &[], Default::default());
        assert_eq!(read(&child, "width"), "20px");
        assert_eq!(read(&child, "height"), "2px");
        assert_eq!(read(&child, "padding-left"), "8px");
        assert_eq!(read(&child, "margin-left"), "4px");
        assert_eq!(read(&child, "--h"), "77px");
    }

    #[test]
    fn calls_bind_lexically_preserve_priority_and_break_cycles() {
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet("
            div { @apply --outer(8px) { padding: 3px; } color: red; }
            @mixin --outer(--size) {
                @private { --ink: var(--color); --color: green; }
                @apply --inner(var(--size), var(--ink));
                @contents { padding: 1px; }
                @apply --outer;
            }
            @mixin --inner(--size: 4px, --color: blue) { width: var(--size); color: var(--color) !important; }
            p { @apply --inner; }
            span { @apply --outer; }
        "));
        let style = |name| engine.compute_style(El(name), None, &[], Default::default());
        let div = style("div");
        assert_eq!(read(&div, "width"), "8px");
        assert_eq!(read(&div, "color"), "rgb(0, 128, 0)");
        assert_eq!(read(&div, "padding-left"), "3px");
        assert_eq!(read(&div, "--ink"), "");
        assert_eq!(div.custom_properties.keys().count(), 0);
        assert_eq!(read(&style("p"), "width"), "4px");
        assert_eq!(read(&style("span"), "padding-left"), "1px");
    }
}
