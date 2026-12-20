//! DOM-S1: the arena DOM, the HTML tokenizer and tree builder, serialization
//! and events, checked against the trees the WHATWG HTML standard prescribes.

use makepad_web_dom::entities::{lookup_entity, NAMED_ENTITIES};
use makepad_web_dom::{
    compute_event_path, dispatch_event, AttrNamespace, Dom, DomError, Event, EventPhase, HtmlParser,
    ListenerId, ListenerOptions, MutationKind, MutationObserverInit, Namespace, NodeId, ObserverId, ParseStep,
    QuirksMode, MAX_TREE_DEPTH,
};

fn find_opt(dom: &Dom, root: NodeId, tag: &str) -> Option<NodeId> {
    dom.descendants(root).find(|&n| dom.element_data(n).is_some_and(|e| e.tag == tag))
}

fn find(dom: &Dom, root: NodeId, tag: &str) -> NodeId {
    find_opt(dom, root, tag).unwrap_or_else(|| panic!("no <{tag}> in {}", dom.serialize_html(root)))
}

/// Parses a document and returns the markup inside its body.
fn body_of(html: &str) -> String {
    let (dom, doc) = HtmlParser::parse_document(html);
    dom.serialize_children(find(&dom, doc, "body"))
}

/// Parses a document one character per `feed`, stepping after each.
fn parse_in_single_chars(html: &str) -> (Dom, NodeId) {
    let (mut dom, doc) = Dom::new_document();
    let mut parser = HtmlParser::new(doc);
    let mut buf = [0u8; 4];
    for c in html.chars() {
        parser.feed(c.encode_utf8(&mut buf));
        assert_ne!(parser.step(&mut dom), ParseStep::Done, "done before the end of {html:?}");
    }
    parser.set_eof();
    while parser.step(&mut dom) != ParseStep::Done {}
    (dom, doc)
}

fn depth(dom: &Dom, node: NodeId) -> usize {
    dom.ancestors(node).count()
}

/// Checks that the parent, sibling and child links under `root` agree.
fn check_links(dom: &Dom, root: NodeId, what: &str) {
    let mut pending = vec![root];
    while let Some(top) = pending.pop() {
        let mut next = Some(top);
        while let Some(id) = next {
            let mut prev = None;
            for child in dom.children(id) {
                assert_eq!(dom.parent(child), Some(id), "{what}: parent link");
                assert_eq!(dom.prev_sibling(child), prev, "{what}: previous-sibling link");
                prev = Some(child);
            }
            assert_eq!(dom.last_child(id), prev, "{what}: last-child link");
            pending.extend(dom.template_content(id));
            next = dom.next_in_tree_order(top, id);
        }
    }
}

#[test]
fn basic_document_structure_and_quirks() {
    let (dom, doc) = HtmlParser::parse_document("<!DOCTYPE html><title>Hi</title><p>Hello");
    assert_eq!(
        dom.serialize_html(doc),
        "<!DOCTYPE html><html><head><title>Hi</title></head><body><p>Hello</p></body></html>",
        "html, head and body are synthesized and open elements closed"
    );
    assert_eq!(dom.quirks_mode(doc), QuirksMode::NoQuirks, "<!DOCTYPE html> is no-quirks");
    let html = dom.document_element(doc).expect("a root element");
    assert_eq!(dom.element_data(html).map(|e| e.tag.as_str()), Some("html"));
    assert_eq!(dom.text_content(find(&dom, doc, "p")), "Hello");

    let quirks = |html: &str| {
        let (dom, doc) = HtmlParser::parse_document(html);
        dom.quirks_mode(doc)
    };
    assert_eq!(quirks("<p>x"), QuirksMode::Quirks, "a missing doctype is quirks");
    assert_eq!(quirks("<!DOCTYPE foo><p>x"), QuirksMode::Quirks, "a doctype not named html is quirks");
    assert_eq!(
        quirks("<!DOCTYPE html PUBLIC \"-//W3C//DTD HTML 3.2 Final//EN\">"),
        QuirksMode::Quirks,
        "an HTML 3.2 public id is quirks"
    );
    assert_eq!(
        quirks("<!DOCTYPE html PUBLIC \"-//W3C//DTD HTML 4.01 Transitional//EN\">"),
        QuirksMode::Quirks,
        "HTML 4.01 Transitional without a system id is quirks"
    );
    assert_eq!(
        quirks(
            "<!DOCTYPE html PUBLIC \"-//W3C//DTD HTML 4.01 Transitional//EN\" \
             \"http://www.w3.org/TR/html4/loose.dtd\">"
        ),
        QuirksMode::LimitedQuirks,
        "HTML 4.01 Transitional with a system id is limited-quirks"
    );
    assert_eq!(
        quirks(
            "<!doctype HTML public '-//W3C//DTD XHTML 1.0 Transitional//EN' \
             'http://www.w3.org/TR/xhtml1/DTD/xhtml1-transitional.dtd'>"
        ),
        QuirksMode::LimitedQuirks,
        "XHTML 1.0 Transitional is limited-quirks"
    );
    assert_eq!(
        quirks("<!DOCTYPE html SYSTEM \"about:legacy-compat\"><p>"),
        QuirksMode::NoQuirks,
        "the legacy-compat doctype is no-quirks"
    );

    // Comments land where each insertion mode puts them, so this document
    // serializes back to itself.
    let commented = "<!--a--><!DOCTYPE html><!--b--><html><!--c--><head></head><!--d-->\
                     <body>x</body><!--e--></html><!--f-->";
    let (dom, doc) = HtmlParser::parse_document(commented);
    assert_eq!(dom.serialize_html(doc), commented, "comments around html, head and body");

    // Attributes of a repeated <html> or <body> merge into the first.
    let (dom, doc) = HtmlParser::parse_document("<html a=1><body b=2><html a=9 c=3><body b=9 d=4>");
    assert_eq!(
        dom.serialize_html(doc),
        "<html a=\"1\" c=\"3\"><head></head><body b=\"2\" d=\"4\"></body></html>",
        "later html/body start tags only add missing attributes"
    );

    // The parser sets a control's form owner while its form is open, and a
    // template's children go to its content fragment.
    let (dom, doc) = HtmlParser::parse_document(
        "<form id=f><input name=a></form><input name=b><template><p>t</p></template>",
    );
    let form = dom.get_element_by_id(doc, "f").expect("the form");
    let owners: Vec<Option<NodeId>> = dom
        .descendants(doc)
        .filter(|&n| dom.is_element(n, Namespace::Html, "input"))
        .map(|n| dom.element_data(n).and_then(|e| e.form.as_ref()).and_then(|f| f.owner))
        .collect();
    assert_eq!(owners, vec![Some(form), None], "only the input inside the form is owned by it");
    let template = find(&dom, doc, "template");
    let content = dom.template_content(template).expect("template content");
    assert_eq!(dom.first_child(template), None, "a template element has no children of its own");
    assert_eq!(dom.serialize_html(content), "<p>t</p>", "they are in its content");
    assert_eq!(dom.serialize_html(template), "<template><p>t</p></template>");
}

#[test]
fn adoption_agency_misnested_formatting() {
    assert_eq!(
        body_of("<p><b>1<i>2</b>3</i></p>"),
        "<p><b>1<i>2</i></b><i>3</i></p>",
        "</b> closes the <i> inside it; the <i> is reopened for the 3"
    );
    assert_eq!(
        body_of("<b>1<p>2</b>3</p>"),
        "<b>1</b><p><b>2</b>3</p>",
        "a block inside the formatting element takes a clone of it"
    );
    assert_eq!(body_of("<a>1<a>2"), "<a>1</a><a>2</a>", "an <a> start tag closes an open <a>");
    assert_eq!(
        body_of("<p><b><i>x</p><p>y"),
        "<p><b><i>x</i></b></p><p><b><i>y</i></b></p>",
        "open formatting elements are reconstructed in the next block"
    );
    assert_eq!(
        body_of("<a><div><div><a>x</a></div></div></a>y"),
        "<a></a><div><a></a><div><a></a><a>x</a></div></div>y",
        "the furthest block case, twice over"
    );
    assert_eq!(
        body_of("<b><b><b><b>x</b></b></b></b><p>y"),
        "<b><b><b><b>x</b></b></b></b><p>y</p>",
        "balanced formatting leaves nothing to reconstruct"
    );
    assert_eq!(
        body_of("<b><b><b><b>x<p>y"),
        "<b><b><b><b>x<p>y</p></b></b></b></b>",
        "a block start tag does not close formatting elements"
    );
}

#[test]
fn table_foster_parenting_and_implicit_tbody() {
    assert_eq!(
        body_of("<table>foo<tr><td>a<td>b<tr><td>c</table>"),
        "foo<table><tbody><tr><td>a</td><td>b</td></tr><tr><td>c</td></tr></tbody></table>",
        "text in a table is fostered before it; tbody is implied; cells and rows close"
    );
    assert_eq!(
        body_of("<table><div>d</div><tr><td>1</td></tr></table>"),
        "<div>d</div><table><tbody><tr><td>1</td></tr></tbody></table>",
        "an element in a table is fostered with its content"
    );
    assert_eq!(
        body_of("<table> <tr><td>x</td></tr> </table>"),
        "<table> <tbody><tr><td>x</td></tr> </tbody></table>",
        "whitespace in a table stays in place"
    );
    assert_eq!(
        body_of("<table><caption>c<col><tr><th>h"),
        "<table><caption>c</caption><colgroup><col></colgroup><tbody><tr><th>h</th></tr></tbody></table>",
        "caption closes on <col>, which implies colgroup"
    );
    assert_eq!(
        body_of("<table><tr><td><table><tr><td>in</table>out</table>"),
        "<table><tbody><tr><td><table><tbody><tr><td>in</td></tr></tbody></table>out</td></tr></tbody></table>",
        "a nested table closes only itself"
    );
    assert_eq!(
        body_of("<ul><li>a<li>b</ul><p>x<p>y<select><option>1<option>2</select>"),
        "<ul><li>a</li><li>b</li></ul><p>x</p><p>y<select><option>1</option><option>2</option></select></p>",
        "li, p and option close implicitly"
    );
    assert_eq!(
        body_of("<dl><dt>t<dd>d<dt>u</dl><h1>a<h2>b</h2>"),
        "<dl><dt>t</dt><dd>d</dd><dt>u</dt></dl><h1>a</h1><h2>b</h2>",
        "dt/dd close each other and a heading closes an open heading"
    );
    assert_eq!(body_of("x</p>y<br></br>"), "x<p></p>y<br><br>", "</p> and </br> without a start tag");

    // In a no-quirks document a table closes an open p; in quirks it nests.
    assert_eq!(body_of("<!DOCTYPE html><p>a<table>"), "<p>a</p><table></table>");
    assert_eq!(body_of("<p>a<table>"), "<p>a<table></table></p>");
}

#[test]
fn rawtext_script_and_style_escaping() {
    let (dom, doc) = HtmlParser::parse_document(
        "<script>if (a < b && \"</scr\" + \"ipt>\") {}</script>\
         <script><!-- <script> </script> --></script>\
         <style>a > b</style><title>a &amp; <b></title>after",
    );
    let head = find(&dom, doc, "head");
    let children: Vec<NodeId> = dom.children(head).collect();
    assert_eq!(children.len(), 4, "two scripts, a style and a title: {}", dom.serialize_html(head));
    assert_eq!(
        dom.text_content(children[0]),
        "if (a < b && \"</scr\" + \"ipt>\") {}",
        "a split end tag inside a string does not close the script"
    );
    assert_eq!(
        dom.text_content(children[1]),
        "<!-- <script> </script> -->",
        "inside <!-- <script> the first </script> does not close the script"
    );
    assert_eq!(dom.text_content(children[2]), "a > b", "style text is raw");
    assert_eq!(dom.serialize_html(children[2]), "<style>a > b</style>", "style serializes unescaped");
    assert_eq!(dom.text_content(children[3]), "a & <b>", "title decodes references but not tags");
    assert_eq!(
        dom.serialize_html(children[3]),
        "<title>a &amp; &lt;b&gt;</title>",
        "title text serializes escaped"
    );
    assert_eq!(dom.serialize_children(find(&dom, doc, "body")), "after");

    // A comment that mentions a script is only a comment.
    let (dom, doc) = HtmlParser::parse_document("<!-- <script> --><p>x");
    assert!(find_opt(&dom, doc, "script").is_none(), "no script element from a comment");
    assert_eq!(dom.serialize_html(doc), "<!-- <script> --><html><head></head><body><p>x</p></body></html>");

    assert_eq!(
        body_of("<textarea>\n<p>&lt;</textarea><pre>\n\nx</pre><xmp><b>&amp;</xmp>"),
        "<textarea>&lt;p&gt;&lt;</textarea><pre>\nx</pre><xmp><b>&amp;</xmp>",
        "textarea is RCDATA, xmp is raw text, and one leading newline is dropped"
    );
    assert_eq!(
        body_of("<body><noscript><p>fallback</p></noscript><plaintext></plaintext><b>"),
        "<noscript><p>fallback</p></noscript><plaintext></plaintext><b></plaintext>",
        "noscript is raw text with scripting on; plaintext never ends"
    );
    assert_eq!(
        body_of("<body><!-- a --!><!--><!---><!--b--x--><?pi?><!x>"),
        "<!-- a --><!----><!----><!--b--x--><!--?pi?--><!--x-->",
        "comment end variants and bogus comments"
    );
}

#[test]
fn script_pause_and_document_write() {
    let (mut dom, doc) = Dom::new_document();
    let mut parser = HtmlParser::new(doc);
    parser.feed("<body><template><div><script>inert()</script></div></template><p>after</p>");
    parser.set_eof();
    assert_eq!(parser.step(&mut dom), ParseStep::Done, "a script inside a template never pauses the parser");
    assert!(find_opt(&dom, doc, "p").is_some());

    let (mut dom, doc) = Dom::new_document();
    let mut parser = HtmlParser::new(doc);
    parser.feed("<body><script>one()</script><p>after</p>");
    let ParseStep::ExecuteScript(script) = parser.step(&mut dom) else {
        panic!("the parser pauses at </script>");
    };
    assert_eq!(dom.text_content(script), "one()", "the paused script is complete");
    let data = dom.element_data(script).expect("a script element");
    assert!(data.parser_inserted && !data.already_started, "script flags at the pause");
    assert!(find_opt(&dom, doc, "p").is_none(), "nothing after </script> is parsed at the pause");

    parser.insert_at_cursor("<span>inj");
    parser.insert_at_cursor("ected</span>");
    assert_eq!(parser.step(&mut dom), ParseStep::NeedInput, "all fed input is parsed");
    let body = find(&dom, doc, "body");
    assert_eq!(
        dom.serialize_children(body),
        "<script>one()</script><span>injected</span><p>after</p>",
        "written text is parsed right after the script, before the rest of the input"
    );

    // A script written by a script: the inner one's writes come before the
    // rest of the outer one's, as in a browser.
    parser.feed("<script>outer()</script><p>rest</p>");
    let ParseStep::ExecuteScript(outer) = parser.step(&mut dom) else {
        panic!("the parser pauses at the second </script>");
    };
    parser.insert_at_cursor("<script>inner()</script><i>B</i>");
    let ParseStep::ExecuteScript(inner) = parser.step_inserted(&mut dom) else {
        panic!("the written script pauses the parser too");
    };
    assert_eq!(dom.text_content(inner), "inner()");
    assert_ne!(inner, outer);
    parser.insert_at_cursor("<u>Z</u>");
    assert_eq!(parser.step_inserted(&mut dom), ParseStep::NeedInput, "the inner script's own write is parsed");
    parser.script_done();
    assert_eq!(parser.step_inserted(&mut dom), ParseStep::NeedInput, "the outer write is parsed to its end");
    assert!(
        dom.serialize_children(body).ends_with("<script>inner()</script><u>Z</u><i>B</i>"),
        "the pump stops at the insertion point: {}",
        dom.serialize_children(body)
    );
    parser.insert_at_cursor("<s>C</s>");
    parser.set_eof();
    assert_eq!(parser.step(&mut dom), ParseStep::Done);
    assert_eq!(
        dom.serialize_children(body),
        "<script>one()</script><span>injected</span><p>after</p>\
         <script>outer()</script><script>inner()</script><u>Z</u><i>B</i><s>C</s><p>rest</p>"
    );
    assert_eq!(parser.step(&mut dom), ParseStep::Done, "a finished parser stays finished");

    // An unclosed script at the end of the input never runs.
    let (mut dom, doc) = Dom::new_document();
    let mut parser = HtmlParser::new(doc);
    parser.feed("<script>cut(");
    parser.set_eof();
    assert_eq!(parser.step(&mut dom), ParseStep::Done, "no pause for a script cut off by the end");
    let script = find(&dom, doc, "script");
    assert!(dom.element_data(script).is_some_and(|e| e.already_started), "it is marked as started");
}

#[test]
fn foreign_content_svg_camelcase() {
    let (dom, doc) = HtmlParser::parse_document(
        "<svg viewbox=\"0 0 24 24\"><lineargradient><stop/></lineargradient></svg><p>after",
    );
    let body = find(&dom, doc, "body");
    assert_eq!(
        dom.serialize_children(body),
        "<svg viewBox=\"0 0 24 24\"><linearGradient><stop></stop></linearGradient></svg><p>after</p>",
        "SVG names get their mixed case and the p is back in HTML"
    );
    let svg = find(&dom, doc, "svg");
    let gradient = find(&dom, doc, "linearGradient");
    let stop = find(&dom, doc, "stop");
    let p = find(&dom, doc, "p");
    assert_eq!(dom.get_attr(svg, "viewBox"), Some("0 0 24 24"));
    assert_eq!(dom.get_attr(svg, "viewbox"), None, "the lowercase attribute name is gone");
    for (node, ns) in [(svg, Namespace::Svg), (gradient, Namespace::Svg), (stop, Namespace::Svg), (p, Namespace::Html)] {
        assert_eq!(dom.element_data(node).map(|e| e.ns), Some(ns), "namespace of {}", dom.serialize_html(node));
    }
    assert_eq!(dom.parent(p), Some(body), "the p is a sibling of the svg, not inside it");
    assert_eq!(dom.first_child(stop), None, "<stop/> is closed by its slash");

    assert_eq!(body_of("<svg><p>x"), "<svg></svg><p>x</p>", "an HTML start tag breaks out of SVG");
    assert_eq!(body_of("<svg><![CDATA[a<b]]></svg>"), "<svg>a&lt;b</svg>", "CDATA is text in foreign content");
    assert_eq!(
        body_of("<div><![CDATA[x]]></div>"),
        "<div><!--[CDATA[x]]--></div>",
        "CDATA is a bogus comment in HTML content"
    );

    let (dom, doc) = HtmlParser::parse_document(
        "<svg><foreignobject><div>x</div></foreignobject><a xlink:href=\"#t\"></a></svg>\
         <math definitionurl=\"u\"><mi>y</mi><annotation-xml encoding=\"text/HTML\"><b>z</b></annotation-xml></math>",
    );
    assert_eq!(
        dom.serialize_children(find(&dom, doc, "body")),
        "<svg><foreignObject><div>x</div></foreignObject><a xlink:href=\"#t\"></a></svg>\
         <math definitionURL=\"u\"><mi>y</mi><annotation-xml encoding=\"text/HTML\"><b>z</b></annotation-xml></math>"
    );
    let ns = |tag: &str| dom.element_data(find(&dom, doc, tag)).map(|e| e.ns);
    assert_eq!(ns("foreignObject"), Some(Namespace::Svg));
    assert_eq!(ns("div"), Some(Namespace::Html), "foreignObject is an HTML integration point");
    assert_eq!(ns("a"), Some(Namespace::Svg), "<a> inside svg stays SVG");
    assert_eq!(ns("mi"), Some(Namespace::MathMl));
    assert_eq!(ns("b"), Some(Namespace::Html), "annotation-xml with an HTML encoding holds HTML");
    let link = find(&dom, doc, "a");
    let attr = &dom.element_data(link).expect("element").attrs[0];
    assert_eq!((attr.ns, attr.name.as_str()), (AttrNamespace::XLink, "xlink:href"));
}

#[test]
fn entities_and_c1_replacements() {
    let (dom, doc) = HtmlParser::parse_document(
        "<p>&amp; &lt; &copy; &NotEqualTilde; &#128; &#0; &copy 2024 &notit; &#x1F600; &#xD800; &#99999999999; \
         &unknown; &#; &#x; &</p>\
         <a href=\"?a=1&copy=2&amp;b&lt=3&copy\" title=&quot;x&gt>t</a>",
    );
    assert_eq!(
        dom.text_content(find(&dom, doc, "p")),
        "& < \u{A9} \u{2242}\u{338} \u{20AC} \u{FFFD} \u{A9} 2024 \u{AC}it; \u{1F600} \u{FFFD} \u{FFFD} \
         &unknown; &#; &#x; &",
        "named, numeric, C1, NUL, legacy and non-references in text"
    );
    let a = find(&dom, doc, "a");
    assert_eq!(
        dom.get_attr(a, "href"),
        Some("?a=1&copy=2&b&lt=3\u{A9}"),
        "a legacy name before = stays text in an attribute; elsewhere it decodes"
    );
    assert_eq!(dom.get_attr(a, "title"), Some("\"x>"), "references in an unquoted value");

    let not_equal_tilde = lookup_entity("NotEqualTilde;").expect("in the table");
    assert_eq!(not_equal_tilde.chars().count(), 2, "NotEqualTilde is two code points");
    assert_eq!(not_equal_tilde, "\u{2242}\u{338}");
    assert_eq!(lookup_entity("mdash;"), Some("\u{2014}"));
    assert_eq!(lookup_entity("nbsp"), Some("\u{A0}"), "a legacy name without semicolon");
    assert_eq!(lookup_entity("mdash"), None, "mdash needs its semicolon");
    assert_eq!(NAMED_ENTITIES.len(), 2231, "the standard's full list");
    for &(name, value) in &NAMED_ENTITIES {
        let chars: Vec<_> = name.chars().chain(['!']).collect();
        let matched = makepad_web_dom::entities::match_entity_prefix(&chars);
        assert_eq!(matched, Some((name.len(), value)), "{name}");
        assert_eq!(makepad_web_dom::entities::match_entity_prefix_bytes(name.as_bytes()), matched);
    }
    assert!(
        NAMED_ENTITIES.windows(2).all(|w| w[0].0.as_bytes() < w[1].0.as_bytes()),
        "the table is sorted for binary search"
    );

    // Every C1 code with a Windows-1252 meaning maps to it.
    assert_eq!(
        body_of("&#x80;&#x82;&#x8A;&#x91;&#x92;&#x99;&#x9F;&#x81;"),
        "\u{20AC}\u{201A}\u{160}\u{2018}\u{2019}\u{2122}\u{178}\u{81}"
    );
    // The serializer escapes what the parser would otherwise read as markup.
    assert_eq!(
        body_of("<p title='a\"&lt;&amp;'>&lt;&nbsp;&amp;&gt;"),
        "<p title=\"a&quot;<&amp;\">&lt;&nbsp;&amp;&gt;</p>"
    );
}

#[test]
fn fragment_parsing_inner_html() {
    let (mut dom, doc) = HtmlParser::parse_document("<!DOCTYPE html><table><tr id=row></tr></table>");
    let live_before = dom.node_count();

    let cells = HtmlParser::parse_fragment(&mut dom, "tr", Namespace::Html, "<td>x</td><td>y</td>");
    assert!(dom.node(cells).is_some_and(|n| n.is_fragment()), "the result is a document fragment");
    let children: Vec<NodeId> = dom.children(cells).collect();
    assert_eq!(children.len(), 2, "two cells and no html/body wrapper");
    assert!(children.iter().all(|&c| dom.is_element(c, Namespace::Html, "td")));
    assert_eq!(dom.serialize_html(cells), "<td>x</td><td>y</td>");
    assert_eq!(dom.node_count(), live_before + 5, "only the fragment, its cells and their text were added");
    assert_eq!(dom.subtree_root(children[0]), cells, "the fragment is not connected");

    // The fragment moves into the real row in one step.
    let row = dom.get_element_by_id(doc, "row").expect("the row");
    dom.append_child(row, cells).expect("fragment insertion");
    assert_eq!(dom.serialize_html(row), "<tr id=\"row\"><td>x</td><td>y</td></tr>");
    assert_eq!(dom.first_child(cells), None, "the fragment is empty afterwards");

    let mut fragment = |tag: &str, ns: Namespace, html: &str| {
        let f = HtmlParser::parse_fragment(&mut dom, tag, ns, html);
        dom.serialize_html(f)
    };
    assert_eq!(fragment("div", Namespace::Html, "<p>a<p>b"), "<p>a</p><p>b</p>", "body context");
    assert_eq!(fragment("td", Namespace::Html, "<td>x"), "x", "a cell start tag is dropped inside a cell");
    assert_eq!(fragment("table", Namespace::Html, "<td>x"), "<tbody><tr><td>x</td></tr></tbody>");
    assert_eq!(fragment("select", Namespace::Html, "<option>1<p>2"), "<option>12</option>");
    assert_eq!(fragment("title", Namespace::Html, "<b>&amp;</b>"), "&lt;b&gt;&amp;&lt;/b&gt;", "RCDATA context");
    assert_eq!(fragment("script", Namespace::Html, "a<b>&amp;"), "a&lt;b&gt;&amp;amp;", "script data context");
    assert_eq!(fragment("template", Namespace::Html, "<tr><td>x"), "<tr><td>x</td></tr>", "template context");
    assert_eq!(fragment("html", Namespace::Html, "x"), "<head></head><body>x</body>", "html context");
    assert_eq!(
        fragment("svg", Namespace::Svg, "<circle/><lineargradient/><p>x"),
        "<circle></circle><linearGradient></linearGradient><p>x</p>",
        "foreign context"
    );
    assert_eq!(
        fragment("div", Namespace::Html, "<script>s()</script><template><b>t</b></template>"),
        "<script>s()</script><template><b>t</b></template>",
        "a script in a fragment does not pause; template content serializes"
    );
}

#[test]
fn dom_mutations_and_cycle_rejection() {
    let (mut dom, doc) = Dom::new_document();
    let html = dom.create_element(Namespace::Html, "html");
    let body = dom.create_element(Namespace::Html, "body");
    let a = dom.create_element(Namespace::Html, "div");
    let b = dom.create_element(Namespace::Html, "div");
    let c = dom.create_element(Namespace::Html, "span");
    let text = dom.create_text("hi");
    dom.append_child(doc, html).expect("root element");
    dom.append_child(html, body).expect("body");
    dom.append_child(body, a).expect("a");
    dom.append_child(body, c).expect("c");
    dom.insert_before(body, b, Some(c)).expect("b before c");
    dom.append_child(c, text).expect("text");
    dom.set_attr(a, "id", "a");
    dom.set_attr(b, "id", "b");
    dom.set_attr(c, "id", "c");
    dom.set_attr(c, "class", "x  y x");
    assert_eq!(
        dom.serialize_html(body),
        "<body><div id=\"a\"></div><div id=\"b\"></div><span id=\"c\" class=\"x  y x\">hi</span></body>",
        "append_child and insert_before order"
    );
    assert_eq!(dom.element_data(c).map(|e| e.classes.clone()), Some(vec!["x".to_string(), "y".to_string()]));
    assert_eq!((dom.prev_sibling(b), dom.next_sibling(b)), (Some(a), Some(c)), "sibling links");
    assert_eq!((dom.first_child(body), dom.last_child(body)), (Some(a), Some(c)), "child links");
    assert_eq!(dom.text_content(body), "hi");
    assert!(dom.is_connected(doc, text) && dom.subtree_root(text) == doc);

    // Invalid insertions are refused and leave the tree as it was.
    let before = dom.serialize_html(doc);
    assert_eq!(dom.append_child(c, body), Err(DomError::HierarchyRequest), "a node under its descendant");
    assert_eq!(dom.append_child(a, a), Err(DomError::HierarchyRequest), "a node under itself");
    assert_eq!(dom.append_child(text, a), Err(DomError::HierarchyRequest), "a child under a text node");
    assert_eq!(dom.append_child(a, doc), Err(DomError::HierarchyRequest), "a document as a child");
    let stray = dom.create_element(Namespace::Html, "html");
    assert_eq!(dom.append_child(doc, stray), Err(DomError::HierarchyRequest), "a second root element");
    let stray_text = dom.create_text("t");
    assert_eq!(dom.append_child(doc, stray_text), Err(DomError::HierarchyRequest), "text under a document");
    assert_eq!(dom.insert_before(a, stray, Some(c)), Err(DomError::NotFound), "a reference that is no child");
    assert_eq!(dom.remove_child(a, c), Err(DomError::NotFound), "removing a node from a non-parent");
    let template = dom.create_element(Namespace::Html, "template");
    let content = dom.template_content(template).expect("template content");
    dom.append_child(content, stray).expect("into template content");
    assert_eq!(dom.append_child(stray, template), Err(DomError::HierarchyRequest), "a template inside its own content");
    assert_eq!(dom.serialize_html(doc), before, "refused insertions change nothing");

    // Moving: an attached node leaves its old parent; the id index follows.
    let generation = dom.generation();
    dom.append_child(a, c).expect("move c under a");
    assert!(dom.generation() > generation, "a move counts as a mutation");
    assert_eq!(dom.serialize_children(body), "<div id=\"a\"><span id=\"c\" class=\"x  y x\">hi</span></div><div id=\"b\"></div>");
    assert_eq!(dom.get_element_by_id(doc, "c"), Some(c), "found after reparenting");
    dom.remove_child(body, a).expect("remove a");
    assert_eq!(dom.get_element_by_id(doc, "a"), None, "a removed subtree is out of the document's ids");
    assert_eq!(dom.get_element_by_id(doc, "c"), None, "and so are its descendants");
    assert_eq!(dom.get_element_by_id(a, "c"), Some(c), "but found under its own root");
    assert!(!dom.is_connected(doc, c) && dom.subtree_root(c) == a);
    dom.insert_before(body, a, Some(b)).expect("back in");
    assert_eq!(dom.get_element_by_id(doc, "c"), Some(c));

    // Duplicate ids resolve to the first in tree order, whatever was set first.
    dom.set_attr(b, "id", "c");
    assert_eq!(dom.get_element_by_id(doc, "c"), Some(c), "c is before b in the tree");
    assert_eq!(dom.get_element_by_id(doc, "b"), None, "the old id is forgotten");
    dom.insert_before(body, b, Some(a)).expect("b first");
    assert_eq!(dom.get_element_by_id(doc, "c"), Some(b), "now b comes first");
    dom.remove_attr(b, "id");
    assert_eq!(dom.get_element_by_id(doc, "c"), Some(c));
    assert_eq!(dom.get_attr(b, "id"), None);
    dom.set_attr(b, "id", "");
    assert_eq!(dom.get_element_by_id(doc, ""), None, "an empty id names no element");
    dom.remove_attr(b, "id");

    // A fragment gives up all its children at once, in order.
    let fragment = dom.create_fragment();
    let (x, y) = (dom.create_element(Namespace::Html, "i"), dom.create_comment("y"));
    dom.append_child(fragment, x).expect("x");
    dom.append_child(fragment, y).expect("y");
    let observer = ObserverId(7);
    dom.observe(
        observer,
        body,
        MutationObserverInit { child_list: true, attributes: true, subtree: true, attribute_old_value: true, ..Default::default() },
    );
    dom.insert_before(body, fragment, Some(a)).expect("fragment before a");
    assert_eq!(dom.serialize_children(body), "<div></div><i></i><!--y--><div id=\"a\"><span id=\"c\" class=\"x  y x\">hi</span></div>");
    assert_eq!(dom.first_child(fragment), None, "the fragment is emptied");
    dom.set_attr(c, "class", "z");
    dom.append_character_data(text, "!");
    let records = dom.take_mutation_records(observer);
    assert_eq!(records.len(), 2, "one child-list and one attribute record; character data was not asked for");
    assert_eq!(
        (records[0].kind, records[0].target, records[0].added_nodes.as_slice(), records[0].previous_sibling, records[0].next_sibling),
        (MutationKind::ChildList, body, &[x, y][..], Some(b), Some(a)),
        "the fragment insertion is one record"
    );
    assert_eq!(
        (records[1].kind, records[1].target, records[1].attribute_name.as_deref(), records[1].old_value.as_deref()),
        (MutationKind::Attributes, c, Some("class"), Some("x  y x")),
        "a subtree attribute change with its old value"
    );
    assert!(dom.take_mutation_records(observer).is_empty(), "taking records clears them");
    dom.disconnect_observer(observer);

    // Freeing releases the subtree, its ids and its slots.
    let live = dom.node_count();
    dom.free_subtree(a);
    assert_eq!(dom.node_count(), live - 3, "a, c and the text are gone");
    assert!(dom.node(c).is_none() && dom.get_element_by_id(doc, "c").is_none());
    assert_eq!(dom.serialize_children(body), "<div></div><i></i><!--y-->");
    let reused = dom.create_text("new");
    assert!([a, c, text].contains(&reused), "a freed slot is reused");
}

#[test]
fn character_data_records_capture_each_requested_prefix_once() {
    let (mut dom, doc) = Dom::new_document();
    let root = dom.create_element(Namespace::Html, "html");
    let text = dom.create_text("");
    let comment = dom.create_comment("first");
    dom.append_child(doc, root).unwrap();
    dom.append_child(root, text).unwrap();
    dom.append_child(root, comment).unwrap();
    let (plain, old) = (ObserverId(1), ObserverId(2));
    let init = MutationObserverInit { character_data: true, subtree: true, ..Default::default() };
    dom.observe(plain, root, init.clone());
    dom.observe(old, text, init.clone());
    dom.observe(old, root, MutationObserverInit { character_data_old_value: true, ..init });
    dom.append_character_data(text, "ø");
    dom.append_character_data(text, "k");
    dom.set_character_data(text, "");
    dom.set_character_data(comment, "second");
    dom.append_character_data(root, "no character data");
    let records = dom.take_mutation_records(plain);
    assert_eq!(records.len(), 4);
    assert!(records.iter().all(|r| r.old_value.is_none() && r.kind == MutationKind::CharacterData));
    let records = dom.take_mutation_records(old);
    assert_eq!(records.iter().map(|r| (r.target, r.old_value.as_deref())).collect::<Vec<_>>(),
        [(text, Some("")), (text, Some("ø")), (text, Some("øk")), (comment, Some("first"))]);
}

#[test]
fn event_propagation_path_and_fuzz_safety() {
    let (mut dom, doc) = HtmlParser::parse_document("<!DOCTYPE html><body><div><span>t</span></div>");
    let html = find(&dom, doc, "html");
    let body = find(&dom, doc, "body");
    let div = find(&dom, doc, "div");
    let span = find(&dom, doc, "span");
    assert_eq!(compute_event_path(&dom, span), vec![doc, html, body, div, span], "root to target");
    let detached = dom.create_element(Namespace::Html, "p");
    assert_eq!(compute_event_path(&dom, detached), vec![detached], "a detached node is its own path");

    let capture = ListenerOptions { capture: true, ..Default::default() };
    let bubble = ListenerOptions::default();
    assert!(dom.add_event_listener(body, "click", ListenerId(1), capture));
    assert!(dom.add_event_listener(body, "click", ListenerId(2), bubble));
    assert!(dom.add_event_listener(span, "click", ListenerId(3), bubble));
    assert!(dom.add_event_listener(span, "click", ListenerId(4), capture));
    assert!(dom.add_event_listener(div, "click", ListenerId(5), bubble));
    assert!(dom.add_event_listener(div, "click", ListenerId(6), ListenerOptions { once: true, ..bubble }));
    assert!(dom.add_event_listener(div, "other", ListenerId(9), bubble));
    assert!(!dom.add_event_listener(body, "click", ListenerId(1), capture), "a duplicate listener is refused");

    let mut calls = Vec::new();
    let mut event = Event::new("click", true, true);
    let not_canceled = dispatch_event(&mut dom, span, &mut event, |_, event, call| {
        assert_eq!(event.current_target, Some(call.current_target));
        calls.push((call.listener.0, call.phase));
    });
    assert!(not_canceled);
    assert_eq!(
        calls,
        vec![
            (1, EventPhase::Capturing),
            (4, EventPhase::AtTarget),
            (3, EventPhase::AtTarget),
            (5, EventPhase::Bubbling),
            (6, EventPhase::Bubbling),
            (2, EventPhase::Bubbling),
        ],
        "capture down, the target's capturing then bubbling listeners, bubble up"
    );
    assert_eq!((event.target, event.current_target, event.phase), (Some(span), None, EventPhase::None));

    // stopPropagation ends the walk after the current node; a once listener
    // is gone; preventDefault cancels; a listener removed mid-dispatch is skipped.
    let mut calls = Vec::new();
    let mut event = Event::new("click", true, true);
    let not_canceled = dispatch_event(&mut dom, span, &mut event, |dom, event, call| {
        calls.push(call.listener.0);
        match call.listener.0 {
            4 => assert!(dom.remove_event_listener(span, "click", ListenerId(3), false)),
            5 => {
                event.stop_propagation();
                event.prevent_default();
            }
            _ => {}
        }
    });
    assert_eq!(calls, vec![1, 4, 5], "3 was removed, 6 ran once already, 2 is past the stop");
    assert!(!not_canceled && event.default_prevented());

    let mut calls = Vec::new();
    let mut event = Event::new("click", false, true);
    dom.add_event_listener(span, "click", ListenerId(7), ListenerOptions { passive: true, ..bubble });
    dom.add_event_listener(span, "click", ListenerId(8), bubble);
    let not_canceled = dispatch_event(&mut dom, span, &mut event, |_, event, call| {
        calls.push(call.listener.0);
        match call.listener.0 {
            7 => event.prevent_default(),
            4 => event.stop_immediate_propagation(),
            _ => {}
        }
    });
    assert_eq!(calls, vec![1, 4], "stopImmediatePropagation ends the dispatch at once");
    assert!(not_canceled);
    let mut calls = Vec::new();
    let mut event = Event::new("click", false, true);
    let not_canceled = dispatch_event(&mut dom, div, &mut event, |_, _, call| calls.push(call.listener.0));
    assert_eq!(calls, vec![1, 5], "a non-bubbling event at div: capture above, then the target only");
    assert!(not_canceled);
    let mut event = Event::new("click", false, true);
    assert!(dom.remove_event_listener(span, "click", ListenerId(4), true));
    assert!(
        dispatch_event(&mut dom, span, &mut event, |_, event, call| {
            if call.listener.0 == 7 {
                event.prevent_default();
            }
        }),
        "preventDefault in a passive listener is ignored"
    );

    // Malformed and adversarial input: every one parses to the end, in one
    // go and one character at a time alike, into a tree of bounded size.
    let nested_divs = "<div>".repeat(500);
    let deep_inline = "<span>".repeat(300) + "x";
    let misnested = "<b><i>".repeat(40) + "x" + &"</b></i>".repeat(40);
    let list_items = "<li>".repeat(200);
    let nested_tables = "<table><tr><td>".repeat(60);
    let stray_ends = "</div></table></p></b></td></html></body></svg>".repeat(20);
    let entity_soup = "&&#&#x&amp&amp;&#0;&#x110000;&notin&notit;&;".repeat(20);
    let long_reference = format!("&{};<p>&#{};", "a".repeat(200), "9".repeat(200));
    let cases: [&str; 40] = [
        "",
        "<",
        "</",
        "<!",
        "<!-",
        "<!--",
        "<!-- x --",
        "<!-- x --!",
        "<!DOCTYPE",
        "<!DOCTYPE html PUBLIC \"x",
        "<!DOCTYPE html SYSTEM 'y' z>",
        "<div",
        "<div class=\"x",
        "<a href='x' href=y / =z>",
        "</table>x<tr><td>y</td></tr></table>",
        "a\0b<\0div><div \0=\0>\0</div>",
        "<!--\0--><script>\0</script><title>\0</title><plaintext>\0<b>",
        "<table>\0<tr>\0<td>\0</table><select>\0<option>\0</select><svg>\0</svg>",
        "<script>x",
        "<script><!--<script></script>",
        "<title>x<textarea>y",
        "<svg><![CDATA[x",
        "<svg><foreignObject><math><mi><svg><desc><p></svg>",
        "<math><annotation-xml encoding='text/html'><div></math></p>",
        "<select><option><select><input><optgroup><hr><table>",
        "<table><select><tr><td><select></td>",
        "<frameset><frame></frameset>x</html><noframes>y",
        "<html><frameset></frameset></html><frameset>",
        "<template><tr><td>x</template><template><col></template></template>",
        "<a><table><a><tr><b><td><i>x</a></table>",
        "<p><table><p><caption><p><table></caption>",
        "<head></head><meta><body><body a=1></body></html>z<!--c-->",
        "\r\n<pre>\r\n\rx</pre>\r<textarea>\r\n</textarea>\r",
        &nested_divs,
        &deep_inline,
        &misnested,
        &list_items,
        &nested_tables,
        &stray_ends,
        &(entity_soup + &long_reference),
    ];
    for (i, case) in cases.iter().enumerate() {
        let (whole, whole_doc) = HtmlParser::parse_document(case);
        let (chunked, chunked_doc) = parse_in_single_chars(case);
        let markup = whole.serialize_html(whole_doc);
        assert_eq!(markup, chunked.serialize_html(chunked_doc), "case {i}: chunked parsing builds the same tree");
        check_links(&whole, whole_doc, &format!("case {i}"));
        assert!(find_opt(&whole, whole_doc, "body").is_some() || find_opt(&whole, whole_doc, "frameset").is_some(), "case {i}: a body or a frameset exists");
        let chars = case.chars().count();
        assert!(
            whole.node_count() <= 2 * chars + 8,
            "case {i}: {} nodes from {chars} characters",
            whole.node_count()
        );
        assert!(markup.len() <= 16 * case.len() + 64, "case {i}: {} bytes of markup", markup.len());
    }

    // 500 nested divs keep their full depth; far deeper markup is flattened
    // at MAX_TREE_DEPTH without losing an element.
    let (dom, doc) = HtmlParser::parse_document(&nested_divs);
    let deepest = dom.descendants(doc).last().expect("nodes");
    assert_eq!(depth(&dom, deepest), 502, "the innermost div sits under the document, html, body and 499 divs");
    let very_deep = "<div>".repeat(4 * MAX_TREE_DEPTH) + "x";
    let (dom, doc) = HtmlParser::parse_document(&very_deep);
    let divs = dom.descendants(doc).filter(|&n| dom.is_element(n, Namespace::Html, "div")).count();
    assert_eq!(divs, 4 * MAX_TREE_DEPTH, "every div is in the tree");
    let max_depth = dom.descendants(doc).map(|n| depth(&dom, n)).max().unwrap_or(0);
    assert!(max_depth <= MAX_TREE_DEPTH + 2, "depth {max_depth} is bounded");
    assert_eq!(dom.text_content(find(&dom, doc, "body")), "x", "the text survives");
}

#[test]
fn visit_retained_nodes_reports_open_afe_head_form() {
    // The formatting element and form are both off the open stack at this script.
    let (mut dom, doc) = Dom::new_document();
    let mut parser = HtmlParser::new(doc);
    parser.feed("<head></head><body><form><p><b></p><div><script></script>");
    assert!(matches!(parser.step(&mut dom), ParseStep::ExecuteScript(_)));
    let mut held = std::collections::HashSet::new();
    parser.visit_retained_nodes(|n| { held.insert(n); });
    assert!(held.contains(&doc));
    for tag in ["html", "head", "body", "form", "b", "div"] {
        assert!(held.contains(&find(&dom, doc, tag)), "missing parser reference to {tag}");
    }
}

#[test]
fn parse_fragment_bounded_enforces_limit_and_cleans_up() {
    let (mut dom, doc) = HtmlParser::parse_document("<p id=original>Keep");
    let start = dom.node_count();
    let original = dom.get_element_by_id(doc, "original").unwrap();
    let fragment = HtmlParser::parse_fragment_bounded(&mut dom, "div", Namespace::Html, "<b>x", start + 2).unwrap();
    assert_eq!(dom.serialize_children(fragment), "<b>x</b>");
    dom.free_subtree(fragment);
    let empty = HtmlParser::parse_fragment_bounded(&mut dom, "template", Namespace::Html, "", start).unwrap();
    dom.free_subtree(empty);
    let mut formatting = String::from("<p>");
    for i in 0..100 { formatting.push_str(&format!("<b a={i}>")); }
    formatting.push_str("</p>");
    formatting.push_str(&"<p>x</p>".repeat(20));
    for (html, remaining) in [
        ("<i id=temporary>x".to_owned(), 1),
        ("<div>".repeat(50_000), 10),
        (formatting, 120),
    ] {
        assert_eq!(HtmlParser::parse_fragment_bounded(&mut dom, "div", Namespace::Html, &html, start + remaining), None);
        assert_eq!(dom.node_count(), start, "discarded all parser allocations");
        assert_eq!(dom.get_element_by_id(doc, "temporary"), None);
        assert_eq!(dom.get_element_by_id(doc, "original"), Some(original));
    }
}

#[test]
fn parser_set_max_nodes_stops_main_parse_and_doc_write() {
    for inserted in [false, true] {
        let (mut dom, doc) = Dom::new_document();
        let mut parser = HtmlParser::new(doc);
        if inserted {
            parser.feed("<body><script></script>");
            assert!(matches!(parser.step(&mut dom), ParseStep::ExecuteScript(_)));
            parser.insert_at_cursor("<i><i><i><i><i><i>");
        } else {
            parser.feed("<i><i><i><i><i><i>");
        }
        let limit = dom.node_count() + 3;
        parser.set_max_nodes(Some(limit));
        let step = if inserted { parser.step_inserted(&mut dom) } else { parser.step(&mut dom) };
        assert_eq!(step, ParseStep::Done);
        assert!(parser.node_limit_exceeded());
        assert_eq!(dom.node_count(), limit + 1);
    }
}
