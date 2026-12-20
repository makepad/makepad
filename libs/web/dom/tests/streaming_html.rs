//! Incremental tree construction and speculative discovery at script pauses.

use makepad_web_dom::tree_builder::PreloadKind;
use makepad_web_dom::{Dom, HtmlParser, Namespace, ParseStep, MAX_TREE_DEPTH};

#[test]
fn first_chunk_is_visible_and_preloads_run_ahead_of_scripts() {
    let (mut dom, doc) = Dom::new_document();
    let mut parser = HtmlParser::new(doc);
    parser.enable_preload_scanner();
    parser.push_bytes(b"<p id=first>visible\xf0\x9f");
    assert_eq!(parser.step(&mut dom), ParseStep::NeedInput);
    let first = dom.get_element_by_id(doc, "first").unwrap();
    assert_eq!(dom.text_content(first), "visible");
    parser.push_bytes(b"\x8c\x8d</p><scr");
    assert_eq!(parser.step(&mut dom), ParseStep::NeedInput);
    assert_eq!(dom.text_content(first), "visible🌍");
    parser.push_bytes(b"ipt src='boot.js'>let s='<img src=fake>';</script><li");
    let ParseStep::ExecuteScript(script) = parser.step(&mut dom) else { panic!("no script pause") };
    assert_eq!(dom.get_attr(script, "src"), Some("boot.js"));
    let ahead = concat!(
        "nk href='a&amp;b' rel='alternate StyleSheet'>",
        "<!--<img src=comment>--><textarea><img src=text></textarea>",
        "<noscript><img src=noscript></noscript><template><img src=inert></template>",
        "<img id=later src='海.png'><link rel=PRELOAD as=font href=/font integrity=digest>"
    );
    for chunk in ahead.as_bytes().chunks(1) { parser.push_bytes(chunk); }
    let hints = parser.take_preloads();
    assert_eq!(hints.iter().map(|h| (h.kind, h.url())).collect::<Vec<_>>(), vec![
        (PreloadKind::Script, "boot.js"),
        (PreloadKind::StyleSheet, "a&b"),
        (PreloadKind::Image, "海.png"),
        (PreloadKind::Preload, "/font"),
    ]);
    assert_eq!(hints[3].tag.attr("integrity"), Some("digest"));
    assert!(parser.take_preloads().is_empty());
    assert_eq!(dom.get_element_by_id(doc, "later"), None);
    parser.insert_at_cursor("<b id=write>写\r");
    parser.insert_at_cursor("\n入</b>");
    assert_eq!(parser.step_inserted(&mut dom), ParseStep::NeedInput);
    assert_eq!(dom.text_content(dom.get_element_by_id(doc, "write").unwrap()), "写\n入");
    assert_eq!(dom.get_element_by_id(doc, "later"), None);
    parser.finish();
    assert_eq!(parser.step(&mut dom), ParseStep::Done);
    assert_eq!(dom.get_element_by_id(doc, "first"), Some(first));
    assert!(dom.get_element_by_id(doc, "later").is_some());
    assert_eq!(parser.flattened_elements(), 0);
}

#[test]
fn every_byte_split_preserves_decoding_and_html_states() {
    let html = "\u{feff}<!DOCTYPE html PUBLIC 'π'><p title='&#x1f30d;海&amp;🐈'>a\r\n文<é&#65;©&gt;⛄";
    let (whole, doc) = HtmlParser::parse_document(html);
    let expected = whole.serialize_html(doc);
    assert!(expected.contains("🌍海&amp;🐈"));
    let bytes = html.as_bytes();
    for split in 0..=bytes.len() {
        let (mut dom, doc) = Dom::new_document();
        let mut parser = HtmlParser::new(doc);
        parser.push_bytes(&bytes[..split]);
        assert_eq!(parser.step(&mut dom), ParseStep::NeedInput);
        parser.push_bytes(&bytes[split..]);
        parser.finish();
        assert_eq!(parser.step(&mut dom), ParseStep::Done);
        assert_eq!(dom.serialize_html(doc), expected, "split {split}");
    }
}

#[test]
fn malformed_utf8_and_numeric_references_across_single_byte_chunks() {
    let (mut dom, doc) = Dom::new_document();
    let mut parser = HtmlParser::new(doc);
    let bytes = b"\xe2\x82Z\xff\xf0\x9f\x8c!";
    for chunk in [b"<p id=t>".as_slice(), bytes, b"&#", &vec![b'0'; 2048], b"65;\xf0\x9f"] {
        for byte in chunk.chunks(1) {
            parser.push_bytes(byte);
            assert_eq!(parser.step(&mut dom), ParseStep::NeedInput);
        }
    }
    parser.finish();
    assert_eq!(parser.step(&mut dom), ParseStep::Done);
    let text = dom.text_content(dom.get_element_by_id(doc, "t").unwrap());
    assert_eq!(text, format!("{}A\u{fffd}", String::from_utf8_lossy(bytes)));
}

#[test]
fn malformed_deep_tree_has_bounded_open_stack_and_iterative_teardown() {
    let (mut dom, doc) = Dom::new_document();
    let mut parser = HtmlParser::new(doc);
    let markup = "<div>".repeat(5_000) + "tail</broken";
    for chunk in markup.as_bytes().chunks(257) {
        parser.push_bytes(chunk);
        assert_eq!(parser.step(&mut dom), ParseStep::NeedInput);
    }
    let mut retained = 0;
    parser.visit_retained_nodes(|_| retained += 1);
    assert!(retained <= MAX_TREE_DEPTH + 5);
    assert!(parser.flattened_elements() > 0);
    parser.finish();
    assert_eq!(parser.step(&mut dom), ParseStep::Done);
    assert!(!parser.node_limit_exceeded());
    assert_eq!(dom.descendants(doc).filter(|&n| dom.is_element(n, Namespace::Html, "div")).count(), 5_000);
    assert_eq!(dom.text_content(dom.document_element(doc).unwrap()), "tail");
    dom.free_subtree(doc);
    assert_eq!(dom.node_count(), 0);
}

#[test]
fn deep_templates_do_not_expose_inert_scripts() {
    let (mut dom, doc) = Dom::new_document();
    let mut parser = HtmlParser::new(doc);
    let depth = MAX_TREE_DEPTH + 8;
    parser.feed(&"<template>".repeat(depth));
    parser.feed(&"</template>".repeat(depth - 1));
    parser.feed("<script>inert()</script></template><script>active()</script>");
    parser.finish();
    let ParseStep::ExecuteScript(script) = parser.step(&mut dom) else { panic!("no active script") };
    assert_eq!(dom.text_content(script), "active()");
    assert_eq!(parser.step(&mut dom), ParseStep::Done);
    assert!(parser.flattened_elements() > 0);
}

#[test]
fn one_byte_feeds_keep_entity_and_script_checkpoints() {
    let source = concat!(
        "\u{feff}<!doctype html><body><p id=p title='A&amp;海'>\r\n🌎&NotEqualTilde;</p>",
        "<script><!-- '<script></script>' -->文</script><div id=end>&#x1F642;</div>"
    );
    let (mut dom, doc) = Dom::new_document();
    let mut parser = HtmlParser::new(doc);
    let mut scripts = 0;
    for byte in source.as_bytes().chunks(1) {
        parser.push_bytes(byte);
        let mut step = parser.step(&mut dom);
        if let ParseStep::ExecuteScript(id) = step {
            scripts += 1;
            assert_eq!(dom.text_content(id), "<!-- '<script></script>' -->文");
            assert!(dom.get_element_by_id(doc, "end").is_none());
            for write in ["<i id=written>\r", "\n&am", "p;&#x", "6F", "22;</i>"] {
                parser.insert_at_cursor(write);
                assert_eq!(parser.step_inserted(&mut dom), ParseStep::NeedInput);
            }
            step = parser.step(&mut dom);
        }
        assert_eq!(step, ParseStep::NeedInput);
    }
    parser.finish();
    assert_eq!(parser.step(&mut dom), ParseStep::Done);
    assert_eq!(scripts, 1);
    let p = dom.get_element_by_id(doc, "p").unwrap();
    assert_eq!(dom.get_attr(p, "title"), Some("A&海"));
    assert_eq!(dom.text_content(p), "\n🌎\u{2242}\u{338}");
    assert_eq!(dom.text_content(dom.get_element_by_id(doc, "written").unwrap()), "\n&漢");
    assert_eq!(dom.text_content(dom.get_element_by_id(doc, "end").unwrap()), "🙂");
}

#[test]
fn discovery_preserves_policy_order_and_skips_unselected_sources() {
    let (_, doc) = Dom::new_document();
    let mut parser = HtmlParser::new(doc);
    parser.enable_preload_scanner();
    let markup = concat!(
        "<link rel=dns-prefetch href=//assets.test>",
        "<template><base href=/wrong/><meta name=referrer content=unsafe-url></template>",
        "<base href=/lib/><link rel=preconnect href=https://assets.test crossorigin>",
        "<meta name=referrer content=no-referrer>",
        "<meta http-equiv=Content-Security-Policy content=\"img-src 'none'\">",
        "<svg><script src=foreign.js></script></svg>",
        "<picture><source srcset=a.png><img src=b.png></picture>",
        "<img srcset='large.png 2x' src=small.png><img loading=lazy src=lazy.png>",
        "<img src=visible.png>",
        "<link rel=ModulePreload href=child.mjs>",
    );
    for chunk in markup.as_bytes().chunks(3) { parser.push_bytes(chunk); }
    let hints = parser.take_preloads();
    assert_eq!(hints.iter().map(|h| (h.kind, h.url())).collect::<Vec<_>>(), [
        (PreloadKind::DnsPrefetch, "//assets.test"),
        (PreloadKind::Base, "/lib/"),
        (PreloadKind::Preconnect, "https://assets.test"),
        (PreloadKind::Policy, ""),
        (PreloadKind::Policy, ""),
        (PreloadKind::Image, "visible.png"),
        (PreloadKind::ModulePreload, "child.mjs"),
    ]);
    assert_eq!(hints[3].tag.attr("content"), Some("no-referrer"));
}
