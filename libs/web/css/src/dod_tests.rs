#![forbid(unsafe_code)]
//! Layered custom properties (Stylo's chaining rule: sharing, merging into small layers,
//! tombstones, flattening, equality, the sibling-function count, the registered-property reset
//! and identical redeclarations), the 1,024-bit ancestor filter with packed rule hashes, and the
//! 16-byte hot rule array with its single-class bucket match.

use crate::cascade_match::SelectorEvent;
use crate::custom_props::CustomProperties;
use crate::engine::{Origin, RuleHot, StyleEngine, HOT_BUCKET_MATCH, HOT_CONTAINER, HOT_MEDIA, HOT_SCOPE};
use crate::scoping::ShadowStyleCtx;
use crate::selector::{parse_selector_str, ComplexSelector, PseudoState, SelectorElement};
use crate::tokenizer::{serialize, tokenize, Token};
use crate::values::{LengthOrAuto, LengthPercentage};
use crate::{AncestorBloom, ComputedStyle, ContainerScope, StyleScratch, ViewportCtx};
use std::collections::HashMap;
use std::sync::Arc;

fn toks(s: &str) -> Arc<Vec<Token>> {
    Arc::new(tokenize(s))
}

fn snapshot(p: &CustomProperties) -> HashMap<String, Arc<Vec<Token>>> {
    p.iter().map(|(k, v)| (k.to_string(), Arc::clone(v))).collect()
}

fn root_map() -> Arc<CustomProperties> {
    Arc::new((0..300).map(|i| (format!("--p{i}"), toks(&format!("{i}px")))).collect())
}

/// `p` agrees with the plain map `want` through every read API, and its sibling-function count
/// with its live values.
fn assert_parity(p: &CustomProperties, want: &HashMap<String, Arc<Vec<Token>>>, what: &str) {
    assert_eq!(p.len(), want.len(), "{what}: len");
    assert_eq!(p.is_empty(), want.is_empty(), "{what}: is_empty");
    let mut keys: Vec<&str> = p.keys().map(|k| &**k).collect();
    keys.sort_unstable();
    let yielded = keys.len();
    keys.dedup();
    assert_eq!(keys.len(), yielded, "{what}: keys() yields each live name once");
    let mut want_keys: Vec<&str> = want.keys().map(String::as_str).collect();
    want_keys.sort_unstable();
    assert_eq!(keys, want_keys, "{what}: keys");
    assert_eq!(p.values().count(), want.len(), "{what}: values");
    for (k, v) in p {
        assert_eq!(**v, *want[&**k], "{what}: iter value of {k}");
    }
    for (k, v) in want {
        assert_eq!(p.get(k).map(|t| &**t), Some(&**v), "{what}: get {k}");
    }
    assert_eq!(p.sibling_fn_count(), p.sibling_fn_recount(), "{what}: sibling-function count");
    assert_eq!(p.has_sibling_fn_value(), p.sibling_fn_recount() != 0, "{what}: has_sibling_fn_value");
}

#[test]
fn custom_properties_layered_chain_shares_parent_and_avoids_full_clone() {
    let root = root_map();
    let root_before = snapshot(&root);
    assert_eq!((root.len(), root.depth()), (300, 0));

    // 500 children each override one of the 300: one own entry each over the shared root.
    let children: Vec<Arc<CustomProperties>> = (0..500)
        .map(|i| CustomProperties::from_parent(Arc::clone(&root), vec![(Arc::from(format!("--p{}", i % 300)), Some(toks("over")))]))
        .collect();
    for (i, c) in children.iter().enumerate() {
        assert!(c.parent_arc().is_some_and(|p| Arc::ptr_eq(p, &root)), "child {i} shares the root's Arc");
        assert_eq!((c.own_len(), c.depth(), c.len()), (1, 1, 300), "child {i}: one own entry, one hop, 300 names");
        assert_eq!(serialize(c.get(&format!("--p{}", i % 300)).unwrap()), "over", "child {i}: its override");
        let other = format!("--p{}", (i + 1) % 300);
        assert!(Arc::ptr_eq(c.get(&other).unwrap(), root.get(&other).unwrap()), "child {i}: inherited values are the root's");
        assert!(c.get("--absent").is_none());
    }
    let mut want = root_before.clone();
    want.insert("--p7".into(), toks("over"));
    assert_parity(&children[7], &want, "child 7");

    // Equality: siblings with the same override (fresh but equal Arcs), layered against flat.
    assert_eq!(children[0], children[300], "same parent, same own entries");
    assert_ne!(children[0], children[1]);
    let flat: CustomProperties = children[7].iter().map(|(k, v)| (Arc::clone(k), Arc::clone(v))).collect();
    assert!(flat.parent_arc().is_none());
    assert_eq!(*children[7], flat, "layered equals its flattened copy");

    // A delta that changes nothing returns the parent's very Arc: tokens equal to the parent's
    // in a fresh Arc, the parent's own Arc, the removal of an absent name.
    let p3 = Arc::clone(root.get("--p3").unwrap());
    for (what, delta) in [
        ("equal tokens", vec![(Arc::from("--p3"), Some(toks("3px")))]),
        ("the parent's Arc", vec![(Arc::from("--p3"), Some(Arc::clone(&p3)))]),
        ("an absent name removed", vec![(Arc::from("--absent"), None)]),
    ] {
        assert!(Arc::ptr_eq(&CustomProperties::from_parent(Arc::clone(&root), delta.clone()), &root), "from_parent, {what}");
        assert!(Arc::ptr_eq(&CustomProperties::with_delta(Arc::clone(&root), delta), &root), "with_delta, {what}");
    }

    // Tombstones: removing a name the parent holds hides it here only.
    let hidden = CustomProperties::from_parent(Arc::clone(&root), vec![(Arc::from("--p0"), None), (Arc::from("--nope"), None)]);
    assert_eq!((hidden.own_len(), hidden.len()), (1, 299), "removing an absent name stores nothing");
    let mut want = root_before.clone();
    want.remove("--p0");
    assert_parity(&hidden, &want, "tombstone delta");
    assert_eq!(*hidden, want.iter().map(|(k, v)| (k.clone(), Arc::clone(v))).collect::<CustomProperties>());

    // `insert` (a `String` name, as `HashMap`'s) and `remove` return the previous effective value.
    let mut c = (*children[7]).clone();
    assert_eq!(c.remove("--p8").map(|v| serialize(&v)).as_deref(), Some("8px"));
    assert!(c.get("--p8").is_none() && !c.contains_key("--p8") && c.remove("--p8").is_none());
    assert_eq!(c.remove("--p7").map(|v| serialize(&v)).as_deref(), Some("over"), "own override over a parent name");
    assert_eq!(c.len(), 298);
    assert_eq!(c.insert("--p9".into(), toks("new")).map(|v| serialize(&v)).as_deref(), Some("9px"));
    assert_eq!(c.insert("--p8".into(), toks("back")), None, "a tombstoned name comes back");
    assert_eq!(c.insert(String::from("--fresh"), toks("1")), None);
    let own = c.own_len();
    assert_eq!(c.insert("--p10".into(), toks("10px")).map(|v| serialize(&v)).as_deref(), Some("10px"));
    assert_eq!(c.own_len(), own, "a value equal to the parent's stores no own entry");
    let mut want = root_before.clone();
    want.remove("--p7");
    want.insert("--p9".into(), toks("new"));
    want.insert("--p8".into(), toks("back"));
    want.insert("--fresh".into(), toks("1"));
    assert_parity(&c, &want, "after remove and insert");
    assert_ne!(c, *children[7]);

    // No layer ever changed the root.
    assert_eq!(snapshot(&root), root_before);
    assert!(root_before.iter().all(|(k, v)| Arc::ptr_eq(root.get(k).unwrap(), v)));
}

#[test]
fn custom_properties_stylo_chaining_merges_small_layers_and_flattens_deep_large_ones() {
    let root = root_map();
    let root_before = snapshot(&root);

    // 20 levels each overriding one of five names (some with `sibling-index()`): every level
    // merges into one small layer straight over the root, never a deeper chain.
    let mut layer = Arc::clone(&root);
    let mut want = root_before.clone();
    for level in 0..20 {
        let name = format!("--deep{}", level % 5);
        let v = if level % 3 == 0 { toks(&format!("calc({level}px * sibling-index())")) } else { toks(&format!("{level}px")) };
        want.insert(name.clone(), Arc::clone(&v));
        let next = CustomProperties::from_parent(Arc::clone(&layer), vec![(Arc::from(name), Some(v))]);
        assert_eq!(next.depth(), 1, "level {level}: one hop above the root");
        assert!(next.parent_arc().is_some_and(|p| Arc::ptr_eq(p, &root)), "level {level}: over the root itself");
        assert_eq!(next.own_len(), (level + 1).min(5), "level {level}: own entries");
        assert_parity(&next, &want, &format!("small level {level}"));
        layer = next;
    }
    assert!(layer.has_sibling_fn_value());
    // Removing every sibling-function value (one tombstone, the rest back to plain) clears it.
    let sib: Vec<String> = layer.iter().filter(|(_, v)| crate::tree_count::needs_element(v)).map(|(k, _)| k.to_string()).collect();
    assert!(!sib.is_empty());
    let mut delta = Vec::new();
    for (n, name) in sib.iter().enumerate() {
        let slot = (n > 0).then(|| toks("1px"));
        match &slot { Some(v) => want.insert(name.clone(), Arc::clone(v)), None => want.remove(name) };
        delta.push((Arc::from(name.as_str()), slot));
    }
    let plain = CustomProperties::from_parent(Arc::clone(&layer), delta);
    assert!(!plain.has_sibling_fn_value(), "no sibling-function value is left");
    assert_parity(&plain, &want, "sibling functions removed");

    // Five large layers of nine new names each: chained four deep, then flattened.
    let mut layer = Arc::clone(&root);
    let mut want = root_before.clone();
    for (level, depth) in [1u8, 2, 3, 4, 0].into_iter().enumerate() {
        let delta = (0..9)
            .map(|j| {
                let (name, v) = (format!("--L{level}x{j}"), toks(&format!("{j}px")));
                want.insert(name.clone(), Arc::clone(&v));
                (Arc::from(name), Some(v))
            })
            .collect();
        let next = CustomProperties::from_parent(Arc::clone(&layer), delta);
        assert_eq!(next.depth(), depth, "large level {level}: depth");
        assert_eq!(next.parent_arc().is_none(), depth == 0, "large level {level}: flattened only past depth 4");
        assert_parity(&next, &want, &format!("large level {level}"));
        layer = next;
    }
    assert_eq!(layer.len(), 345);

    // 40 levels each adding a fresh name: merged until the small layer is full, then chained,
    // and never more than four hops deep.
    let mut layer = Arc::clone(&root);
    let mut want = root_before.clone();
    for level in 0..40 {
        let (name, v) = (format!("--fresh{level}"), toks(&format!("{level}px")));
        want.insert(name.clone(), Arc::clone(&v));
        let next = CustomProperties::from_parent(Arc::clone(&layer), vec![(Arc::from(name), Some(v))]);
        assert!(next.depth() <= 4, "level {level}: depth {}", next.depth());
        assert_parity(&next, &want, &format!("fresh level {level}"));
        layer = next;
    }

    assert_eq!(snapshot(&root), root_before, "no layer changed the root");
}

/// `(tag, id, class, parent)`; children of one parent are siblings in row order. A class token
/// `data-x=v` also reads as the attribute `data-x="v"`.
type Row = (&'static str, &'static str, &'static str, Option<usize>);

#[derive(Clone, Copy)]
struct El<'a>(&'a [Row], usize);

impl El<'_> {
    fn sibling(self, forward: bool) -> Option<Self> {
        let parent = self.0[self.1].3;
        let same = |i: &usize| self.0[*i].3 == parent;
        if forward { (self.1 + 1..self.0.len()).find(same) } else { (0..self.1).rev().find(same) }.map(|i| El(self.0, i))
    }
}

impl SelectorElement for El<'_> {
    fn local_name(&self) -> &str { self.0[self.1].0 }
    fn id(&self) -> Option<&str> { Some(self.0[self.1].1).filter(|s| !s.is_empty()) }
    fn has_class(self, class: &str) -> bool { self.0[self.1].2.split_ascii_whitespace().any(|c| c == class) }
    fn attr(&self, name: &str) -> Option<&str> {
        match name {
            "class" => Some(self.0[self.1].2).filter(|s| !s.is_empty()),
            "id" => self.id(),
            _ => self.0[self.1].2.split_ascii_whitespace().find_map(|c| c.strip_prefix(name)?.strip_prefix('=')),
        }
    }
    fn parent_element(self) -> Option<Self> { self.0[self.1].3.map(|p| El(self.0, p)) }
    fn prev_element_sibling(self) -> Option<Self> { self.sibling(false) }
    fn next_element_sibling(self) -> Option<Self> { self.sibling(true) }
    fn first_element_child(self) -> Option<Self> { (0..self.0.len()).find(|&i| self.0[i].3 == Some(self.1)).map(|i| El(self.0, i)) }
    fn is_empty(self) -> bool { self.first_element_child().is_none() }
    fn is_root(self) -> bool { self.0[self.1].3.is_none() }
    fn pseudo_state(self) -> PseudoState { PseudoState::default() }
}

/// An `El` seen as a featureless shadow host (`shadow_host_argument` is `Some`) when `.1` is set.
#[derive(Clone, Copy)]
struct Host<'a>(El<'a>, bool);

impl SelectorElement for Host<'_> {
    fn local_name(&self) -> &str { self.0.local_name() }
    fn id(&self) -> Option<&str> { self.0.id() }
    fn has_class(self, class: &str) -> bool { self.0.has_class(class) }
    fn attr(&self, name: &str) -> Option<&str> { self.0.attr(name) }
    fn parent_element(self) -> Option<Self> { self.0.parent_element().map(|p| Host(p, false)) }
    fn shadow_host_argument(self) -> Option<Self> { self.1.then_some(Host(self.0, false)) }
    fn prev_element_sibling(self) -> Option<Self> { self.0.prev_element_sibling().map(|p| Host(p, false)) }
    fn next_element_sibling(self) -> Option<Self> { self.0.next_element_sibling().map(|p| Host(p, false)) }
    fn first_element_child(self) -> Option<Self> { self.0.first_element_child().map(|p| Host(p, false)) }
    fn is_empty(self) -> bool { self.0.is_empty() }
    fn is_root(self) -> bool { self.0.is_root() }
    fn pseudo_state(self) -> PseudoState { PseudoState::default() }
    fn matches_shadow_host(&self) -> bool { self.1 }
}

#[test]
fn custom_properties_registered_non_inherited_preserves_initial_without_cloning_unregistered() {
    let mut css = String::from(
        "@property --ni { syntax: '<length>'; inherits: false; initial-value: 0px }
         @property --inh { syntax: '<length>'; inherits: true; initial-value: 1px }
         :root {",
    );
    for i in 0..300 {
        css += &format!(" --a{i}: {i};");
    }
    css += " --ni: 5px; --inh: 7px }\n.child { --c: 1 }";
    let mut engine = StyleEngine::new();
    engine.add_author_stylesheet(crate::parse_stylesheet(&css));
    let rows: [Row; 4] = [("html", "", "", None), ("div", "", "child", Some(0)), ("span", "", "", Some(1)), ("p", "", "", Some(0))];
    let vp = ViewportCtx::default();
    let root = engine.compute_style(El(&rows, 0), None, &[], vp);
    let child = engine.compute_style(El(&rows, 1), Some(&root), &[], vp);
    let grandchild = engine.compute_style(El(&rows, 2), Some(&child), &[], vp);
    let plain = engine.compute_style(El(&rows, 3), Some(&root), &[], vp);
    let get = |s: &ComputedStyle, n: &str| s.custom_properties.get(n).map(|t| serialize(t));

    assert_eq!(root.custom_properties.len(), 302);
    assert_eq!(get(&root, "--ni").as_deref(), Some("5px"));
    for (what, s) in [("child", &child), ("grandchild", &grandchild), ("plain", &plain)] {
        assert_eq!(get(s, "--ni").as_deref(), Some("0px"), "{what}: a non-inherited registered name restarts at its initial value");
        assert_eq!(get(s, "--inh").as_deref(), Some("7px"), "{what}: an inherited one keeps the parent's");
        for i in [0, 17, 299] {
            let n = format!("--a{i}");
            assert!(Arc::ptr_eq(s.custom_properties.get(&n).unwrap(), root.custom_properties.get(&n).unwrap()), "{what}: {n} is the root's Arc");
        }
    }
    assert_eq!(get(&child, "--c").as_deref(), Some("1"));
    assert_eq!(get(&grandchild, "--c").as_deref(), Some("1"));
    assert_eq!((child.custom_properties.len(), plain.custom_properties.len()), (303, 302));

    // The reset and the declaration share one layer over the root's map; nothing is copied.
    let over_root = |s: &ComputedStyle| s.custom_properties.parent_arc().is_some_and(|p| Arc::ptr_eq(p, &root.custom_properties));
    assert!(over_root(&child) && child.custom_properties.own_len() == 2, "child: --ni reset and --c over the root");
    assert!(over_root(&plain) && plain.custom_properties.own_len() == 1, "plain: only the --ni reset over the root");
    // Nothing declared and nothing to reset: the parent's very Arc.
    assert!(Arc::ptr_eq(&grandchild.custom_properties, &child.custom_properties));
}

#[test]
fn identical_custom_declarations_share_the_parent_arc_and_keep_attr_taint_exact() {
    // Tailwind's preflight: 35 `--tw-*` names on every element and pseudo-element, 30 literal
    // (one block `Arc` for all) and 5 through `var()` (a fresh, equal `Arc` per element).
    let mut css = String::from("*, ::before, ::after {");
    for i in 0..30 {
        css += &format!(" --tw-a{i}: 0 0 #000{};", i % 10);
    }
    for i in 0..5 {
        css += &format!(" --tw-v{i}: var(--tw-a{i}) {i}px;");
    }
    css += " }\n.tp { --u: attr(data-u) }\n.tc { --u: \"foo\" }";
    let mut engine = StyleEngine::new();
    engine.add_author_stylesheet(crate::parse_stylesheet(&css));
    let rows: [Row; 7] = [
        ("html", "", "", None),
        ("body", "", "", Some(0)),
        ("div", "", "", Some(1)),
        ("span", "", "", Some(2)),
        ("div", "", "tp data-u=foo", Some(1)),
        ("p", "", "tc", Some(4)),
        ("p", "", "", Some(4)),
    ];
    let vp = ViewportCtx::default();
    let mut styles: Vec<ComputedStyle> = Vec::new();
    for n in 0..rows.len() {
        let parent = rows[n].3.map(|p| &styles[p]);
        let style = engine.compute_style(El(&rows, n), parent, &[], vp);
        styles.push(style);
    }
    assert_eq!(styles[0].custom_properties.len(), 35);
    assert_eq!(styles[0].custom_properties.get("--tw-v3").map(|t| serialize(t)).as_deref(), Some("0 0 #0003 3px"));
    for n in 1..4 {
        let parent = rows[n].3.unwrap();
        assert!(Arc::ptr_eq(&styles[n].custom_properties, &styles[parent].custom_properties),
            "row {n}: 35 identical declarations share the parent's Arc");
    }

    // `attr()` taint: a literal value equal to an inherited tainted one is untainted, though it
    // shares the parent's value; a name only inherited keeps the taint.
    let tainted = |s: &ComputedStyle| s.inherited.ext.as_deref().is_some_and(|e| e.custom_taint.iter().any(|n| n == "--u"));
    let u = |s: &ComputedStyle| s.custom_properties.get("--u").map(|t| serialize(t));
    assert_eq!(u(&styles[4]).as_deref(), Some("\"foo\""));
    assert!(tainted(&styles[4]), ".tp: --u comes from attr()");
    assert_eq!(**styles[5].custom_properties.get("--u").unwrap(), **styles[4].custom_properties.get("--u").unwrap(),
        ".tc declares the same tokens");
    assert!(!tainted(&styles[5]), ".tc: its literal --u is not attr()-tainted");
    assert!(tainted(&styles[6]), "an undeclared --u inherits the taint");
}

#[test]
fn ancestor_bloom_1024_low_false_positive_at_100_keys() {
    let sel = |s: &str| -> ComplexSelector { parse_selector_str(s).unwrap().selectors.remove(0) };
    // A 25-level page's ancestors: 100 distinct keys (70 classes, 20 tags, 10 IDs).
    let mut bloom = AncestorBloom::EMPTY;
    let keys: Vec<String> = (0..70).map(|i| format!(".anc-c{i}"))
        .chain((0..20).map(|i| format!("t{i}")))
        .chain((0..10).map(|i| format!("#anc-id{i}")))
        .collect();
    for k in &keys {
        match k.as_bytes()[0] {
            b'.' => bloom.insert_class(&k[1..]),
            b'#' => bloom.insert_id(&k[1..]),
            _ => bloom.insert_tag(k),
        }
    }
    let set: u32 = bloom.bits().iter().map(|w| w.count_ones()).sum();
    assert!(set <= 200, "two bits per key at most ({set})");
    for k in &keys {
        let s = sel(&format!("{k} .subject"));
        assert!(bloom.might_contain_hashes(AncestorBloom::pack_selector_hashes(&s)), "{k}: no false negative");
        assert!(bloom.might_contain(AncestorBloom::for_selector(&s)), "{k}: no false negative (full filter)");
    }
    let passed = (0..1000).filter(|i| {
        bloom.might_contain_hashes(AncestorBloom::pack_selector_hashes(&sel(&format!(".probe{i} .subject"))))
    }).count();
    assert!(passed < 100, "false positive rate {passed}/1000 must stay under 10%");

    // Four keys kept, IDs then classes then types, nearest ancestor first; packed losslessly.
    let h = |d: u8, s: &str, lower: bool| crate::bloom::hash24(d, s, lower);
    let s = sel("#a1 div.k1.k2 > #a2 .k3 span .subject");
    let [h0, h1, h2, h3] = [h(b'#', "a2", false), h(b'#', "a1", false), h(b'.', "k3", false), h(b'.', "k1", false)];
    assert!([h0, h1, h2, h3].iter().all(|&x| x != 0 && x <= 0x00ff_ffff));
    let packed = AncestorBloom::pack_selector_hashes(&s);
    assert_eq!(packed, [h0 | ((h1 & 0xff) << 24), (h1 >> 8) | ((h2 & 0xffff) << 16), (h2 >> 16) | (h3 << 8)]);
    let mut all = AncestorBloom::EMPTY;
    for (id, cls) in [("a1", "k1"), ("a2", "k3")] {
        all.insert_id(id);
        all.insert_class(cls);
    }
    assert!(all.might_contain_hashes(packed), "the four kept keys suffice (.k2 and the types were dropped)");
    let mut missing = AncestorBloom::EMPTY;
    missing.insert_id("a1");
    missing.insert_id("a2");
    missing.insert_class("k3");
    assert!(!missing.might_contain_hashes(packed), "a missing kept key (.k1) rejects");
    assert_eq!(AncestorBloom::pack_selector_hashes(&sel(".x .x > .subject")), [h(b'.', "x", false), 0, 0], "repeated keys once");
    for none in [".subject", ".a + .subject", ":not(.a) .subject", ":is(.a) .subject"] {
        assert_eq!(AncestorBloom::pack_selector_hashes(&sel(none)), [0; 3], "{none}: nothing required on ancestors");
    }
}

#[test]
fn viewport_subjects_keep_active_container_and_generated_rules_between_breakpoints() {
    let mut engine = StyleEngine::new();
    engine.add_author_stylesheet(crate::parse_stylesheet("
        .static::before { content:'caption' }
        .variable::before { content:var(--label) }
        @container (width > 100px) { .child { display:block } }
        @media (min-width: 700px) { .wide { display:flex } .badge::after { width:5vw } }
    "));
    for (width, expected) in [(620., [false, true, true, false, false]),
        (710., [false, true, true, true, true]), (740., [false, true, true, false, true])]
    {
        let mut subjects = crate::ViewportInvalidation::default();
        let vp = |width| ViewportCtx { width, ..Default::default() };
        subjects.include(&engine, vp(width - 20.), vp(width));
        let mut scratch = StyleScratch::new();
        for (class, affected) in ["static", "variable", "child", "wide", "badge"].into_iter().zip(expected) {
            let rows = [("div", "", class, None)];
            assert_eq!(subjects.affects(El(&rows, 0), &mut scratch), affected, "{class} at {width}");
        }
    }
}

#[test]
fn rule_hot_is_16_bytes_and_bucket_match_is_exact_for_elements_and_featureless_hosts() {
    const _: () = assert!(std::mem::size_of::<RuleHot>() == 16);
    assert_eq!(std::mem::size_of::<RuleHot>(), 16, "four rules to a cache line");
    let mut engine = StyleEngine::new();
    engine.add_author_stylesheet(crate::parse_stylesheet(
        ".foo { margin-left: 1px }
         .Foo { margin-left: 2px }
         .foo::before { content: 'x' }
         .foo.bar { margin-left: 3px }
         .a .foo { margin-top: 4px }
         :is(.foo) { padding-left: 5px }
         #lead { margin-bottom: 6px }
         span { padding-bottom: 7px }
         @media (min-width: 1px) { .foo { padding-top: 8px } }
         @scope (.a) { .foo { padding-right: 9px } }",
    ));
    let set = &engine.rules;
    assert_eq!(set.rules.len(), set.rules_hot.len(), "one RuleHot per rule");
    for (i, (r, h)) in set.rules.iter().zip(&set.rules_hot).enumerate() {
        assert_eq!(r.order, (i as u32, 0), "rule {i}: order");
        assert_eq!(h.meta & 0b11, r.origin as u32, "rule {i}: origin");
        assert_eq!(h.hashes, AncestorBloom::pack_selector_hashes(&r.selector), "rule {i}: hashes");
        assert_eq!(h.has_hashes(), !AncestorBloom::for_selector(&r.selector).is_empty(), "rule {i}: hashes iff ancestor keys");
        assert_eq!(h.meta & HOT_MEDIA != 0, r.media != 0, "rule {i}: media bit");
        assert_eq!(h.meta & HOT_CONTAINER != 0, r.container != 0, "rule {i}: container bit");
        assert_eq!(h.meta & HOT_SCOPE != 0, r.scope != 0, "rule {i}: scope bit");
        assert!(h.meta & HOT_BUCKET_MATCH == 0 || (r.scope == 0 && r.selector.pseudo_element.is_none()), "rule {i}");
        assert!(!RuleHot::of(r, true).bucket_is_match(), "rule {i}: a host rule never bucket-matches");
    }
    let first = set.rules.iter().position(|r| r.origin == Origin::Author).unwrap();
    let expect = [
        (".foo", true), (".Foo", true), (".foo::before", false), (".foo.bar", false), (".a .foo", false),
        (":is(.foo)", false), ("#lead", true), ("span", true), ("@media .foo", true), ("@scope .foo", false),
    ];
    assert_eq!(set.rules.len(), first + expect.len());
    for (k, (what, bucket)) in expect.iter().enumerate() {
        assert_eq!(set.rules_hot[first + k].bucket_is_match(), *bucket, "{what}: bucket_is_match");
    }

    // The cascade's matched rules equal the full matcher's, rule for rule, class case included.
    let rows: [Row; 7] = [
        ("html", "", "", None),
        ("div", "", "a", Some(0)),
        ("span", "", "foo", Some(1)),
        ("span", "", "Foo", Some(1)),
        ("p", "lead", "foo bar", Some(0)),
        ("p", "", "xfoo foox FOO", Some(0)),
        ("p", "", " \tfoo  baz ", Some(0)),
    ];
    let author_matches = [
        vec![],
        vec![],
        vec![".foo", ".a .foo", ":is(.foo)", "span", "@media .foo", "@scope .foo"],
        vec![".Foo", "span"],
        vec![".foo", ".foo.bar", ":is(.foo)", "#lead", "@media .foo"],
        vec![],
        vec![".foo", ":is(.foo)", "@media .foo"],
    ];
    let mut scratch = StyleScratch::new();
    let mut matched_by = |el: Host<'_>, events: &mut Vec<(u32, SelectorEvent)>| -> Vec<&'static str> {
        engine.collect_cascade_into(el, None, ContainerScope::EMPTY.queries(ViewportCtx::default(), None, None),
            None, None, &ShadowStyleCtx::default(), None, &mut scratch, events);
        let mut matched: Vec<&str> = scratch.matched.iter().filter(|&&i| i as usize >= first)
            .map(|&i| expect[i as usize - first].0).collect();
        // Every matched rule agrees with the full matcher, and so does every unmatched one.
        for (k, &(what, _)) in expect.iter().enumerate() {
            let r = &engine.rules.rules[first + k];
            if r.selector.pseudo_element.is_none() {
                assert_eq!(matched.contains(&what), engine.match_rule_scope(r, el, None).is_some(), "{what} agrees with the full matcher");
            }
        }
        matched.sort_unstable();
        matched
    };
    for (n, want) in author_matches.iter().enumerate() {
        let mut events: Vec<(u32, SelectorEvent)> = Vec::new();
        let mut want_sorted = want.clone();
        want_sorted.sort_unstable();
        assert_eq!(matched_by(Host(El(&rows, n), false), &mut events), want_sorted, "row {n}: matched author rules");
        // A bucket match still reports Candidate, FullCheck and Matched, as a full check does.
        if n == 2 {
            let foo = first as u32;
            let seen: Vec<SelectorEvent> = events.iter().filter(|e| e.0 == foo).map(|e| e.1).collect();
            assert_eq!(seen, [SelectorEvent::Candidate, SelectorEvent::FullCheck, SelectorEvent::Matched]);
        }
        // The same element as a featureless shadow host: its `class`, `id` and tag still fill
        // the buckets, but it has no type, ID or class to match, so no bucket proves a rule.
        let as_host = matched_by(Host(El(&rows, n), true), &mut Vec::new());
        assert!(as_host.is_empty(), "row {n}: a featureless host matches no author rule, got {as_host:?}");
    }
    let vp = ViewportCtx::default();
    let root = engine.compute_style(El(&rows, 0), None, &[], vp);
    let div = engine.compute_style(El(&rows, 1), Some(&root), &[], vp);
    let left = |el: Host<'_>| engine.compute_style(el, Some(&div), &[], vp).box_style.margin.left;
    assert_eq!(left(Host(El(&rows, 2), false)), LengthOrAuto::Length(LengthPercentage::Px(1.0)), "an element matches .foo");
    assert_ne!(left(Host(El(&rows, 2), true)), LengthOrAuto::Length(LengthPercentage::Px(1.0)), "a featureless host never matches .foo");
}
