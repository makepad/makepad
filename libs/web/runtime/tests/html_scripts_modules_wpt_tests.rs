//! HTML `<script>` execution across documents, `load` and `error` for classic and module
//! scripts, `import()` base URLs and attributes, deferred scripts behind style sheets, and
//! `<template>` contents.

#![forbid(unsafe_code)]

use makepad_web_net::{NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// `(status, content type, body)` per path; the last answer for a path repeats.
#[derive(Clone, Default)]
struct Site(Arc<Mutex<HashMap<String, Vec<(u16, &'static str, &'static str)>>>>);

impl NetTransport for Site {
    fn round_trip(&self, req: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> {
        let url = req.url.to_string();
        let path = url.strip_prefix("https://example.test").unwrap_or(&url);
        let mut files = self.0.lock().unwrap();
        let (status, mime, body) = match files.get_mut(path) {
            Some(answers) if answers.len() > 1 => answers.remove(0),
            Some(answers) => answers[0],
            None => (404, "text/javascript", "log.push('a 404 body ran')"),
        };
        let mut response = RawHttpResponse::new(status, body.as_bytes().to_vec());
        response.headers.push(("Content-Type".into(), mime.into()));
        Ok(response)
    }
}

const JS: &str = "text/javascript";

/// Loads `html` as `/p/page.html`. `log` collects what ran and `say(name)` is an
/// `onload`/`onerror` pair's recorder.
fn load(html: &str, files: &[(&str, u16, &'static str, &'static str)]) -> PageSession {
    let site = Site::default();
    for &(path, status, mime, body) in files {
        site.0.lock().unwrap().entry(path.into()).or_default().push((status, mime, body));
    }
    let mut page = PageSession::with_transport(Size::new(400., 300.), RuntimeConfig::default(), site);
    let prelude = "<!doctype html><script>var log = []; var say = w => e => log.push(w + ':' + e.type);</script>";
    let load = PageCommand::LoadHtml { base_url: "https://example.test/p/page.html".into(), html: format!("{prelude}{html}") };
    page.handle_command(load, &mut FixedTextMeasurer);
    settle(&mut page);
    page
}

fn settle(page: &mut PageSession) {
    page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(2));
    assert!(!page.is_loading(), "the document finished loading");
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    let (ok, value) = events.into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => Some((ok, value)),
        _ => None,
    }).expect("evaluation result");
    assert!(ok, "{source}: {value}");
    value
}

/// An `import()` delays no load event, so an idle page may still be waiting for one.
fn log_of(page: &mut PageSession, entries: usize) -> String {
    let until = Instant::now() + Duration::from_secs(2);
    while eval(page, "log.length").parse::<usize>().unwrap() < entries && Instant::now() < until {
        settle(page);
    }
    sorted_log(page)
}

#[test]
fn markup_body_handlers_are_forwarded_before_returning_to_script() {
    let mut page = load("<body>", &[]);
    assert_eq!(eval(&mut page, r#"
        document.body.outerHTML = "<body onerror='log.push(arguments.callee.length, arguments.length, event)'></body>";
        window.dispatchEvent(new ErrorEvent('error', {message:'first'}));
        document.body.outerHTML = "<body onerror='log.push(arguments.length, event.type)'></body>";
        window.dispatchEvent(new Event('error'));
        log.join(',')
    "#), "5,5,first,1,error");
}

#[test]
fn inline_handler_scopes_preserve_local_bindings_and_the_original_owner() {
    let mut page = load(r#"<form id=f><input id=x onclick="'use strict'; let id = 'local';
        log.push([id, name, elements === f.elements, URL, event.type, (() => value)()]);" name=control value=first>
        <div onclick="log.push(typeof elements)"></div></form>"#, &[]);
    assert_eq!(eval(&mut page, r#"
        const handler = x.onclick;
        document.body.appendChild(x);
        x.value = 'changed';
        handler.call(window, new Event('demo'));
        document.querySelector('div').click();
        log.join('|')
    "#), "local,control,true,https://example.test/p/page.html,demo,changed|undefined");
}

#[test]
fn inline_script_errors_use_document_lines_and_attribute_errors_use_document_url() {
    let mut page = load("<script>onerror = (msg, url, line) => { log.push([url === location.href, line]); return true }</script>\r\n\
        <script>\ntry { throw 1 } catch {}\nthrow 'uncaught';\n</script>\n\
        <script>let = ;</script>\n\
        <button onclick='unknown()'></button><script>document.querySelector('button').click()</script>", &[]);
    assert_eq!(eval(&mut page, "JSON.stringify([log[0], log[1], log[2][0]])"), "[[true,4],[true,6],true]");
}

fn sorted_log(page: &mut PageSession) -> String {
    eval(page, "log.slice().sort().join(' ')")
}

#[test]
fn a_module_element_does_not_replace_its_frame_document() {
    let mut page = load("<iframe src='frame.html'></iframe>", &[
        ("/p/frame.html", 200, "text/html", "<!doctype html><script type=module src='write.js'></script><body>original"),
        ("/p/write.js", 200, JS, "document.write('replacement'); document.close(); parent.log.push(document.body.textContent)"),
    ]);
    assert_eq!(sorted_log(&mut page), "original");
    assert_eq!(eval(&mut page, "var d = frames[0].document; d.write('later'); d.close(); d.body.textContent"), "later");
}

#[test]
fn writing_a_script_with_an_empty_url_does_not_stop_the_parser() {
    let mut page = load(r#"<body><script>
        document.write('<script src=""><\/script><b>first</b>');
        document.write('<b>second</b>');
        log.push(Array.from(document.querySelectorAll('b'), b => b.textContent).join('/'));
    </script>"#, &[]);
    assert_eq!(sorted_log(&mut page), "first/second");
}

#[test]
fn a_script_moved_to_another_document_after_preparation_neither_runs_nor_fires() {
    let mut page = load(
        "<script>var other = document.implementation.createHTMLDocument('');
          function add(name, src, type) {
            const s = document.createElement('script'); s.id = name; if (type) s.type = type;
            s.onload = say(name); s.onerror = say(name); s.src = src; document.head.appendChild(s); return s }
          for (const [n, src, type] of [['classic', 'a.js'], ['missing', 'no.js'], ['module', 'a.js', 'module'],
              ['missingModule', 'no.js', 'module']]) other.body.appendChild(add(n, src, type));
          const ordered = add('ordered', 'a.js'); ordered.async = false; other.body.appendChild(ordered);
          add('stays', 'b.js');</script>
         <script async src=a.js id=parserAsync onload=\"say('parserAsync')(event)\"></script>
         <script defer src=a.js id=parserDefer onload=\"say('parserDefer')(event)\"></script>
         <script type=module id=inlineModule>log.push('inline module ran')</script>
         <script>for (const s of [parserAsync, parserDefer, inlineModule]) other.body.appendChild(s);</script>",
        &[("/p/a.js", 200, JS, "log.push('a moved script ran')"), ("/p/b.js", 200, JS, "log.push('b ran')")],
    );
    assert_eq!(sorted_log(&mut page), "b ran stays:load");
    assert_eq!(eval(&mut page, "document.readyState"), "complete");
}

#[test]
fn a_script_moved_before_preparation_never_runs() {
    let mut page = load(
        "<script>var other = document.implementation.createHTMLDocument('');</script>
         <div id=w><script>other.body.appendChild(w)</script><script>log.push('moved inline ran')</script>
         <script src=a.js onload=\"say('a')(event)\" onerror=\"say('a')(event)\"></script></div>
         <script>log.push('next')</script>",
        &[("/p/a.js", 200, JS, "log.push('moved external ran')")],
    );
    assert_eq!(sorted_log(&mut page), "next");
}

#[test]
fn a_frame_script_moved_out_of_its_document_does_not_run() {
    let mut page = load(
        "<script>var other = document.implementation.createHTMLDocument('');</script><iframe src=f.html></iframe>",
        &[("/p/f.html", 200, "text/html", "<script async src=a.js id=s onload=\"parent.log.push('loaded')\"></script>\
              <script>parent.other.body.appendChild(s)</script>"),
          ("/p/a.js", 200, JS, "parent.log.push('ran')")],
    );
    assert_eq!(sorted_log(&mut page), "");
}

#[test]
fn an_error_status_is_an_error_event_and_the_body_never_runs() {
    let mut page = load(
        "<script src=no.js onload=\"say('classic')(event)\" onerror=\"say('classic')(event)\"></script>
         <script type=module src=no.js onload=\"say('module')(event)\" onerror=\"say('module')(event)\"></script>
         <script type=module onerror=\"say('dependency')(event)\">import './no.js'</script>
         <iframe src=f.html></iframe>",
        &[("/p/f.html", 200, "text/html",
           "<script src=no.js onload=\"parent.say('frame')(event)\" onerror=\"parent.say('frame')(event)\"></script>")],
    );
    assert_eq!(sorted_log(&mut page), "classic:error dependency:error frame:error module:error");
}

#[test]
fn json_css_and_text_modules_load_or_error_by_mime_type() {
    let script = |name: &str, spec: &str, kind: &str| format!(
        "<script type=module onload=\"say('{name}')(event)\" onerror=\"say('{name}')(event)\">\
         import v from '{spec}' with {{ type: '{kind}' }}; log.push(typeof v === 'string' ? v : v.constructor.name)</script>");
    let html = [script("json", "./d.json", "json"), script("css", "./s.css", "css"), script("text", "./t.txt", "text"),
        script("badJson", "./t.txt", "json"), script("badCss", "./d.json", "css"), script("gone", "./no.json", "json")].concat();
    let mut page = load(&html, &[
        ("/p/d.json", 200, "application/json", "{\"a\":1}"),
        ("/p/s.css", 200, "text/css;charset=utf-8", "#x { color: red }"),
        ("/p/t.txt", 200, "text/plain", "words"),
    ]);
    // The good ones run; an inline module script fires no `load`.
    assert_eq!(sorted_log(&mut page), "CSSStyleSheet Object badCss:error badJson:error gone:error words");
}

#[test]
fn dynamic_import_takes_the_css_type_and_refetches_after_a_failed_fetch() {
    let mut page = load(
        "<script>
          const css = () => import('./s.css', { with: { type: 'css' } });
          css().then(a => css().then(b => log.push('sheet:' + (a.default === b.default) + a.default.cssRules.length)));
          import('./s.css', { with: { kind: 'css' } }).catch(e => log.push('attribute:' + e.name));
          import('./late.js').catch(e => import('./late.js')).then(m => log.push('retry:' + m.default));
        </script>",
        &[("/p/s.css", 200, "text/css", "#x { color: red }"),
          ("/p/late.js", 500, JS, ""), ("/p/late.js", 200, JS, "export default 7")],
    );
    assert_eq!(log_of(&mut page, 3), "attribute:TypeError retry:7 sheet:true1");
}

#[test]
fn a_link_error_is_the_same_for_every_importer_and_the_script_still_loads() {
    let mut page = load(
        "<script>window.onerror = m => { log.push(m) };</script>
         <script type=module src=a.js onload=\"log.push('load')\"></script>
         <script type=module src=b.js onload=\"log.push('load')\"></script>",
        &[("/p/a.js", 200, JS, "import { nope } from './c.js'"), ("/p/b.js", 200, JS, "import './a.js'"),
          ("/p/c.js", 200, JS, "export const x = 1")],
    );
    assert_eq!(eval(&mut page, "[log.length, log[0] === log[2], log[1], log[3], /SyntaxError/.test(log[0])].join()"),
        "4,true,load,load,true");
}

#[test]
fn import_resolves_against_the_calling_scripts_base_url() {
    let module = "export default 1";
    let mut page = load(
        "<base href=scripts/foo/>
         <script>
           document.querySelector('base').remove();
           const base = document.createElement('base'); base.href = '../'; document.head.appendChild(base);
           const got = w => m => log.push(w), lost = w => e => log.push(w + ' failed: ' + e.message);
           const ask = (w, spec) => \"import('\" + spec + \"').then(got('\" + w + \"'), lost('\" + w + \"'))\";
           setTimeout(ask('timer', '../../m.js'));
           eval(ask('eval', '../../m.js'));
           import('../../m.js').then(got('direct'), lost('direct'));
         </script>
         <script src=/lib/x.js></script>",
        &[("/p/m.js", 200, JS, module),
          ("/lib/x.js", 200, JS, "import('./dep.js').then(got('external'), lost('external'));\
              eval(ask('externalEval', './dep.js'));\
              setTimeout(() => import('./dep.js').then(got('externalLater'), lost('externalLater')));"),
          ("/lib/dep.js", 200, JS, module)],
    );
    assert_eq!(log_of(&mut page, 6), "direct eval external externalEval externalLater timer");
}

#[test]
fn deferred_and_module_scripts_wait_for_script_blocking_style_sheets() {
    let css = ("/p/a.css", 200, "text/css", ":root { --x: 1 }");
    let read = "log.push(getComputedStyle(document.documentElement).getPropertyValue('--x') || 'early')";
    let inline = format!("<link rel=stylesheet href=a.css><script type=module>{read}</script>");
    let mut page = load(&inline, &[css]);
    assert_eq!(sorted_log(&mut page), "1");
    let mut page = load("<script defer src=r.js></script><link rel=stylesheet href=a.css>",
        &[css, ("/p/r.js", 200, JS,
            "log.push(getComputedStyle(document.documentElement).getPropertyValue('--x') || 'early')")]);
    assert_eq!(sorted_log(&mut page), "1");
}

#[test]
fn template_contents_live_in_an_inert_document_and_deep_clone_with_it() {
    let mut page = load(
        "<template id=t><p>one</p><script>log.push('template script ran')</script><template><b></b></template></template>", &[]);
    for check in [
        "t.content.ownerDocument !== document && t.content.ownerDocument.defaultView === null",
        "t.content.firstChild.ownerDocument === t.content.ownerDocument",
        "(() => { const c = t.cloneNode(true); return c.ownerDocument === document && c.content.childNodes.length === 3 \
           && c.content.ownerDocument === t.content.ownerDocument && c.content.firstChild !== t.content.firstChild })()",
        "t.cloneNode(false).content.childNodes.length === 0",
        "t.content.querySelector('template').content.firstChild.localName === 'b'",
        "log.length === 0",
    ] {
        assert_eq!(eval(&mut page, check), "true", "{check}");
    }
}

#[test]
fn closing_a_frame_while_its_written_script_loads_keeps_the_insertion_point() {
    let mut page = load(r#"<iframe></iframe><script>
        const d = frames[0].document;
        d.write('<body>before<script src="nested.js"><\/script>after');
        d.close();
        log.push('closed');
    </script>"#, &[
        ("/p/nested.js", 200, JS, r#"parent.log.push('begin'); document.write("<script>parent.log.push('inside')</script>"); parent.log.push('end')"#),
    ]);
    assert_eq!(eval(&mut page, "log.join()"), "closed,begin,inside,end");
    assert_eq!(eval(&mut page, "d.body.innerText"), "beforeafter");
}
