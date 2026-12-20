//! `Range.insertNode`, `surroundContents`, `compareBoundaryPoints` and boundary
//! setting: the refusals and tree shapes of DOM §5.5.
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};

fn eval(page: &mut PageSession, source: &str) -> String {
    page.handle_command(
        PageCommand::EvalJs { id: 1, source: source.into() },
        &mut FixedTextMeasurer,
    )
    .into_iter()
    .find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
            assert!(ok, "{value} while evaluating {source}");
            Some(value)
        }
        _ => None,
    })
    .unwrap()
}

fn page() -> PageSession {
    let mut page = PageSession::new(Size::new(400., 200.), RuntimeConfig::default());
    page.handle_command(
        PageCommand::LoadHtml {
            base_url: "https://page.test/".into(),
            html: "<!doctype html><title>Range</title><body></body>".into(),
        },
        &mut FixedTextMeasurer,
    );
    eval(
        &mut page,
        r#"
        function thrown(f) { try { f(); return 'none'; } catch (e) { return e.name; } }
        function at(sn, so, en = sn, eo = so) {
            const r = document.createRange();
            r.setStart(sn, so); r.setEnd(en, eo);
            return r;
        }
        function host(html) {
            document.body.innerHTML = html;
            return document.body.firstChild;
        }
        "#,
    );
    page
}

#[test]
fn insert_node_checks_before_it_changes_the_tree() {
    let mut page = page();
    assert_eq!(
        eval(&mut page, r#"
            const p = host('<p>abcd<!--c--></p>'), text = p.firstChild, comment = p.lastChild;
            const xml = document.implementation.createDocument(null, 'r');
            const pi = xml.createProcessingInstruction('t', 'data');
            const loose = document.createTextNode('loose'), i = () => document.createElement('i');
            const doctype = document.implementation.createDocumentType('a', '', '');
            const two = document.createDocumentFragment(); two.append(i(), i());
            [
                [at(comment, 0), i()], [at(pi, 0), i()], [at(loose, 1), i()], [at(text, 1), text],
                [at(text, 1), p], [at(p, 0), document.body], [at(text, 1), document], [at(text, 1), doctype],
                [at(document, 0), loose], [at(document, 2), i()], [at(document, 0), i()], [at(xml, 1), two],
                [at(xml, 1), doctype],
            ].map(([r, n]) => thrown(() => r.insertNode(n)) === 'HierarchyRequestError').join()
                + '|' + [p.childNodes.length, document.childNodes.length, xml.childNodes.length, two.childNodes.length]
        "#),
        "true,true,true,true,true,true,true,true,true,true,true,true,true|2,2,1,2"
    );
}

#[test]
fn insert_node_splits_text_and_grows_a_collapsed_range() {
    let mut page = page();
    assert_eq!(
        eval(&mut page, r#"
            const p = host('<p>abcd</p>'), r = at(p.firstChild, 2);
            const f = document.createDocumentFragment();
            f.append(document.createElement('i'), document.createElement('b'));
            r.insertNode(f);
            [p.innerHTML, r.startContainer === p.firstChild, r.startOffset, r.endContainer === p, r.endOffset].join('|')
        "#),
        "ab<i></i><b></b>cd|true|2|true|3"
    );
}

#[test]
fn surround_contents_refusals_and_wrapping() {
    let mut page = page();
    assert_eq!(
        eval(&mut page, r#"
            const d = host('<div><p>ab</p><p>cd</p></div>'), a = d.firstChild.firstChild, b = d.lastChild.firstChild;
            const span = () => document.createElement('span');
            const refusals = [
                thrown(() => at(a, 1, b, 1).surroundContents(span())),
                thrown(() => at(a, 0, a, 1).surroundContents(document)),
                thrown(() => at(a, 0, a, 1).surroundContents(document.implementation.createDocumentType('a', '', ''))),
                thrown(() => at(a, 0, a, 1).surroundContents(document.createDocumentFragment())),
                thrown(() => at(a, 0, a, 1).surroundContents(d)),
            ];
            const p = host('<p>abcd</p>');
            refusals.push(thrown(() => at(p.firstChild, 1, p.firstChild, 3).surroundContents(document.createTextNode('x'))));
            const q = host('<p>abcd</p>'), wrapper = span(), r = at(q.firstChild, 1, q.firstChild, 3);
            wrapper.textContent = 'old';
            r.surroundContents(wrapper);
            [refusals.join(), q.innerHTML, r.startContainer === q, r.startOffset, r.endOffset].join('|')
        "#),
        "InvalidStateError,InvalidNodeTypeError,InvalidNodeTypeError,InvalidNodeTypeError,HierarchyRequestError,HierarchyRequestError\
         |a<span>bc</span>d|true|1|2"
    );
}

#[test]
fn boundaries_move_together_and_compare() {
    let mut page = page();
    assert_eq!(
        eval(&mut page, r#"
            const p = host('<p>abcd</p>'), t = p.firstChild, r = at(t, 1, t, 3);
            const other = at(document.createTextNode('xy'), 1);
            const doctype = document.doctype;
            const out = [
                r.compareBoundaryPoints(Range.START_TO_START, r), r.compareBoundaryPoints(Range.START_TO_END, r),
                r.compareBoundaryPoints(Range.END_TO_END, at(p, 1)), r.compareBoundaryPoints(65536 + 3, at(p, 0)),
                thrown(() => r.compareBoundaryPoints(4, r)), thrown(() => r.compareBoundaryPoints(0, other)),
                thrown(() => r.compareBoundaryPoints(0, {})),
                thrown(() => r.setStart(t, -1)), thrown(() => r.setEnd(t, 5)), thrown(() => r.setStart(doctype, 0)),
                thrown(() => r.setStartBefore(document)),
            ];
            r.setStart(t, 4); out.push(r.startOffset, r.endOffset);
            r.setEnd(t, 0); out.push(r.startOffset, r.endOffset);
            r.setStart(other.startContainer, 2); out.push(r.endContainer === other.startContainer, r.endOffset);
            out.join()
        "#),
        "0,1,-1,1,NotSupportedError,WrongDocumentError,TypeError,IndexSizeError,IndexSizeError,InvalidNodeTypeError,InvalidNodeTypeError,4,4,0,0,true,2"
    );
}
