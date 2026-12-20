//! Large groups of dead slots interleaved with long-lived trees and ropes.
#![forbid(unsafe_code)]

use makepad_js::{JsRuntime, JsValue};

fn eval(rt: &mut JsRuntime, source: &str) -> JsValue {
    rt.eval(source, "gc.js").unwrap_or_else(|e| panic!("{}", rt.describe_exception(&e)))
}

#[test]
fn shared_leaves_survive_page_reuse_and_tree_rotations() {
    let mut rt = JsRuntime::new();
    eval(&mut rt, r#"
        var roots = [];
        function grow(i) {
            let leaf = { a: i, b: i + 1, c: null, d: false, e: [i, { n: i + 2 }],
                         get value() { return this.e[1].n; } };
            return { left: { leaf }, right: { leaf } };
        }
        function check() {
            for (let i = 0; i < roots.length; i++) {
                let tree = roots[i], x = tree.left.leaf;
                if (x !== tree.right.leaf || x.value !== i + 2 || x.e[0] !== i) return false;
            }
            return true;
        }
        for (let i = 0; i < 2048; i++) roots.push(grow(i));
    "#);
    rt.collect_garbage(None);
    let full = rt.heap_stats();
    for _ in 0..3 {
        eval(&mut rt, r#"
            for (let i = 0; i < roots.length; i++) {
                if (i % 5) roots[i] = grow(i);
                else {
                    let t = roots[i], left = t.left;
                    t.left = t.right;
                    t.right = left;
                }
            }
        "#);
        rt.collect_garbage(None);
        assert_eq!(eval(&mut rt, "check()"), JsValue::TRUE);
    }
    eval(&mut rt, "roots.length = 0");
    rt.collect_garbage(None);
    let end = rt.heap_stats();
    assert!(end.objects + 2048 * 6 <= full.objects);
    assert!(end.paged_bytes < full.paged_bytes);
}

#[test]
fn deep_shared_chain_retains_weak_values_until_both_paths_are_cut() {
    let mut rt = JsRuntime::new();
    eval(&mut rt, r#"
        var top, weak, links = new WeakMap();
        (function() {
            let leaf = { n: 0 }, key = {};
            weak = new WeakRef(leaf);
            links.set(leaf, { key });
            links.set(key, { leaf, data: [1, 2, 3] });
            top = leaf;
            for (let n = 1; n <= 8193; n++) top = { n, left: top, right: [top] };
        })();
        function check() {
            let node = top;
            while (node.n) {
                if (node.left && node.left !== node.right[0]) return false;
                node = node.right[0];
            }
            let end = links.get(links.get(node).key);
            return end.leaf === node && end.data[2] === 3;
        }
    "#);
    rt.collect_garbage(None);
    let full = rt.heap_stats().objects;
    assert_eq!(eval(&mut rt, "check()"), JsValue::TRUE);
    eval(&mut rt, "top.left = null");
    rt.collect_garbage(None);
    assert_eq!(eval(&mut rt, "check()"), JsValue::TRUE);
    eval(&mut rt, "top.right[0] = null");
    rt.collect_garbage(None);
    assert!(rt.heap_stats().objects + 2 * 8192 <= full);
    assert_eq!(eval(&mut rt, "weak.deref() === undefined"), JsValue::TRUE);
}

#[test]
fn mixed_string_words_keep_ropes_flat_text_and_lone_surrogates() {
    let mut rt = JsRuntime::new();
    eval(&mut rt, r#"
        var texts = [];
        function fill() {
            for (let i = 0; i < 5000; i++) {
                let a = String.fromCharCode(65 + i % 20).repeat(40);
                let b = a + i;
                if (i % 3 === 0) b.indexOf('Z');
                if (i % 5 === 0) texts.push([a, b, b + b, String.fromCharCode(0xd800 + i % 128)]);
            }
        }
        fill();
    "#);
    rt.collect_garbage(None);
    let before = rt.heap_stats();
    rt.collect_garbage(None);
    assert_eq!(rt.heap_stats().allocated_bytes, before.allocated_bytes);
    assert_eq!(eval(&mut rt, r#"
        texts.every(([a, b, c, d], j) => {
            let i = j * 5, s = String.fromCharCode(65 + i % 20).repeat(40);
            return a === s && b === s + i && c === b + b && d.charCodeAt(0) === 0xd800 + i % 128;
        })
    "#), JsValue::TRUE);
    rt.collect_garbage(None);
    assert_eq!(eval(&mut rt, "texts[999][2] === texts[999][1].repeat(2)"), JsValue::TRUE);
    eval(&mut rt, "texts.length = 0");
    rt.collect_garbage(None);
    assert!(rt.heap_stats().strings + 3000 <= before.strings);
}

#[test]
fn old_numeric_arrays_trace_new_references_after_mutation_and_reuse() {
    let mut rt = JsRuntime::new();
    let stress = rt.register_native_fn("stress", 1, |cx, _, args| {
        cx.vm.heap.stress_minor_gc(args.first() == Some(&JsValue::TRUE));
        Ok(JsValue::UNDEFINED)
    });
    rt.set_global("stress", JsValue::from_obj(stress));
    eval(&mut rt, "var rows = Array.from({length: 130}, (_, i) => [i, i + 1, i + 2]); stress(true)");
    for _ in 0..8 {
        rt.collect_garbage(None);
    }
    eval(&mut rt, r#"
        rows[0][1] = { x: 41 };
        rows[63].splice(1, 1, { x: 42 });
        rows[64].push({ x: 43 });
        rows[129].fill({ x: 44 });
        for (let i = 1; i < 63; i++) rows[i] = null;
    "#);
    for _ in 0..8 {
        rt.collect_garbage(None);
    }
    eval(&mut rt, "for (let i = 1; i < 63; i++) rows[i] = [{ x: i }]; stress(false)");
    rt.collect_garbage(None);
    assert_eq!(eval(&mut rt, r#"
        rows[0][1].x === 41 && rows[63][1].x === 42 &&
        rows[64][3].x === 43 && rows[129][0].x === 44 &&
        rows.slice(1, 63).every((a, i) => a[0].x === i + 1)
    "#), JsValue::TRUE);
}

#[test]
fn rope_in_a_recycled_slot_keeps_children_in_higher_words() {
    let mut rt = JsRuntime::new();
    eval(&mut rt, r#"
        var top;
        for (let i = 0; i < 1000; i++) top = "x".repeat(48) + i;
    "#);
    rt.collect_garbage(None);
    // The last rope survives at a high index. Its new parent fills a
    // hole left by one of the strings below it.
    eval(&mut rt, "top = top + top");
    rt.collect_garbage(None);
    assert_eq!(eval(&mut rt, "top === ('x'.repeat(48) + '999').repeat(2)"), JsValue::TRUE);
}
