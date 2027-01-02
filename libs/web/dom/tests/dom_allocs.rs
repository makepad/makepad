//! Heap allocations of parsing and cloning. The bounds are for cargo runs: under the JIT the
//! counting allocator sees nothing and only the trees are checked.

#[path = "../../../../platform/src/test_alloc.rs"]
mod test_alloc;

use makepad_web_dom::HtmlParser;
use test_alloc::measured;

const ROWS: usize = 40;

/// Five elements a row, with the names, classes and values common pages use.
fn page() -> String {
    let row = |i: usize| format!(
        "<div class=\"row item\" id=\"r{i}\"><a href=\"/wiki/Page_{i}\" title=\"Page {i}\" class=\"link\">Page {i}</a>\
         <span class=\"note\">n</span><p lang=en>text</p><img src=\"//upload.example.org/thumbs/{i}/picture.png\" alt=\"\"></div>");
    format!("<!DOCTYPE html><html><head><title>t</title></head><body>{}</body></html>", (0..ROWS).map(row).collect::<String>())
}

#[test]
fn short_names_classes_and_values_do_not_allocate() {
    let html = page();
    let mut parsed = None;
    let parse = measured(|| parsed = Some(HtmlParser::parse_document(&html)));
    let (mut dom, doc) = parsed.unwrap();
    let elements = dom.descendants(doc).filter(|&n| dom.element_data(n).is_some()).count();
    assert_eq!(elements, 4 + 5 * ROWS);
    let out = dom.serialize_html(doc);
    assert!(out.contains("<div class=\"row item\" id=\"r7\"><a href=\"/wiki/Page_7\" title=\"Page 7\" class=\"link\">Page 7</a>"));
    assert!(out.contains("<img src=\"//upload.example.org/thumbs/7/picture.png\" alt=\"\">"));

    let body = dom.descendants(doc).find(|&n| dom.is_element(n, makepad_web_dom::Namespace::Html, "body")).unwrap();
    let limit = 2 * dom.node_count();
    let clone = measured(|| { dom.clone_node(body, true, limit).unwrap(); });
    println!("{elements} elements: {parse} allocations to parse, {clone} to clone");
    // An element keeps its lists of attributes and of classes, and any text over 24 bytes.
    assert!(parse <= 16 * elements / 5, "{parse} allocations to parse {elements} elements");
    assert!(clone <= 5 * elements / 2, "{clone} allocations to clone {elements} elements");
}

#[test]
fn the_words_of_a_paragraph_join_one_allocation() {
    let page = |words: usize| format!("<!DOCTYPE html><body><p>{}</p>", "word &amp; ".repeat(words));
    let count = |words: usize| {
        let html = page(words);
        let mut parsed = None;
        let count = measured(|| parsed = Some(HtmlParser::parse_document(&html)));
        let (dom, doc) = parsed.unwrap();
        assert_eq!(dom.text_content(dom.first_child(doc).and_then(|n| dom.next_sibling(n)).unwrap()), "word & ".repeat(words));
        count
    };
    let (few, many) = (count(10), count(1000));
    println!("{few} allocations for 10 words, {many} for 1000");
    // The input window grows, the text node does not.
    assert!(many <= few + 4, "{many} allocations for 1000 words, {few} for 10");
}

#[test]
fn formatting_elements_reuse_their_attribute_lists() {
    let links = |n: usize| format!("<!DOCTYPE html><body>{}", "<a href=/x><b id=y>t</b></a>".repeat(n));
    let count = |n: usize| {
        let html = links(n);
        let mut parsed = None;
        let count = measured(|| parsed = Some(HtmlParser::parse_document(&html)));
        let (dom, doc) = parsed.unwrap();
        assert_eq!(dom.text_content(dom.first_child(doc).and_then(|n| dom.next_sibling(n)).unwrap()).len(), n);
        count
    };
    let (few, many) = (count(100), count(200));
    println!("{few} allocations for 100 links, {many} for 200");
    // Each link keeps two attribute lists and one text.
    assert!(many - few.min(many) <= 3 * 100 + 20, "{} allocations for 100 more links", many - few);
}
