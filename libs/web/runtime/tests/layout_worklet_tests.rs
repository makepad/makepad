#![forbid(unsafe_code)]

use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::Duration;

fn page(origin: &str, body: &str, module: &str) -> PageSession {
    let base = Url::parse(origin).unwrap();
    let mut transport = MockTransport::default();
    for (path, mime, source) in [("", "text/html", body), ("boxes.js", "text/javascript", module),
        ("sizes.js", "text/javascript", "export const offset = 13;")] {
        let mut response = RawHttpResponse::new(200, source.as_bytes());
        response.headers.push(("Content-Type".into(), mime.into()));
        transport.insert("GET", &Url::parse_with_base(path, &base).unwrap(), response);
    }
    let mut page = PageSession::with_transport(Size::new(640., 480.), RuntimeConfig::default(), transport);
    page.handle_command(PageCommand::Navigate { url: origin.into() }, &mut FixedTextMeasurer);
    page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(3));
    page
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let command = PageCommand::EvalJs { id: 1, source: source.into() };
    let events = page.handle_command(command, &mut FixedTextMeasurer);
    for event in events {
        if let RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) = event {
            assert!(ok, "{value} while evaluating {source}");
            return value;
        }
    }
    panic!("No script result");
}

fn load(page: &mut PageSession) {
    eval(page, "var state = 'loading'; CSS.layoutWorklet.addModule('boxes.js').then(() => state = 'ready', e => state = String(e)); 0");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while eval(page, "state") == "loading" {
        assert!(std::time::Instant::now() < deadline, "Module did not settle");
        for event in page.tick(false, &mut FixedTextMeasurer) {
            if let RuntimeEvent::Page(PageEvent::Console { message, .. }) = event { eprintln!("{message}"); }
        }
        std::thread::yield_now();
    }
    assert_eq!(eval(page, "state"), "ready");
}

#[test]
fn display_and_secure_context() {
    let mut tab = page("http://layout.test/", "<!doctype html><div id=t></div>", "");
    assert_eq!(eval(&mut tab, "typeof CSS.layoutWorklet"), "undefined");
    assert_eq!(eval(&mut tab, "CSS.supports('display', 'layout()') || CSS.supports('display','layout(inherit)')"), "false");
    assert_eq!(eval(&mut tab, "t.style.display = 'inline LAYOUT( Row )'; [t.style.display, getComputedStyle(t).display].join()"),
        "inline layout(Row),inline layout(Row)");
    assert_eq!(eval(&mut tab, "t.style.display = 'grid'; getComputedStyle(t).display"), "grid");
}

#[test]
fn nested_fragments_are_measured_by_the_child_and_placed_by_the_parent() {
    let mut tab = page("https://layout.test/", r#"<!doctype html>
        <div id=p style="display:layout(Row); width:120px; position:relative; --gap:7">
            <div id=c style="display:layout(Cell); height:auto; --width:40"></div>
        </div>"#, r#"
        import {offset} from './sizes.js';
        registerLayout("Cell", class {
            async intrinsicSizes() { return {minContentSize: 10, maxContentSize: 20}; }
            async layout(children, edges, constraints) {
                return {autoBlockSize: constraints.data.height, data:{width: constraints.fixedInlineSize}, baseline:8};
            }
        });
        registerLayout("Row", class {
            static get inputProperties() { return ["--gap"]; }
            static get childInputProperties() { return ["--width"]; }
            async intrinsicSizes([child]) { return child.intrinsicSizes(); }
            async layout([child], edges, constraints, map) {
                const f = await child.layoutNextFragment({fixedInlineSize:+child.styleMap.get('--width'), data:{height:23}});
                f.inlineOffset = offset;
                f.blockOffset = +map.get('--gap');
                return {autoBlockSize:f.data.width + f.blockSize + f.baseline, childFragments:[f]};
            }
        });
    "#);
    assert_eq!(eval(&mut tab, "[CSS.layoutWorklet instanceof Worklet, CSS.layoutWorklet === CSS.layoutWorklet, typeof registerLayout].join()"), "true,true,undefined");
    load(&mut tab);
    assert_eq!(eval(&mut tab, "[p.offsetHeight,c.offsetWidth,c.offsetHeight,c.offsetTop,c.offsetLeft].join()"), "71,40,23,7,13");
    assert_eq!(eval(&mut tab, "p.style.setProperty('--gap','9'); c.offsetTop"), "9");
}

#[test]
fn invalid_options_cloning_and_callback_errors_are_isolated() {
    let mut tab = page("https://layout.test/", r#"<!doctype html>
        <div id=p style="display:layout(demo); width:min-content"><div style="width:29px;height:17px"></div></div>"#, r#"
        class Demo {
            async intrinsicSizes() { return {minContentSize:31, maxContentSize:47}; }
            async layout([child]) {
                try { await child.layoutNextFragment({data:{fn(){}}}); }
                catch (e) { if (e.name === 'DataCloneError') return {autoBlockSize:42}; }
                return {};
            }
        }
        try { registerLayout("demo", class extends Demo {static get layoutOptions(){return {sizing:"bad"}}}); }
        catch (e) { if (e instanceof TypeError && typeof document === "undefined") registerLayout("demo", Demo); }
        registerLayout("broken", class extends Demo {layout(){throw Error("fallback");}});
    "#);
    load(&mut tab);
    assert_eq!(eval(&mut tab, "var ran=false; Promise.resolve().then(()=>ran=true); [p.offsetWidth,p.offsetHeight,ran].join()"), "31,42,false");
    assert_eq!(eval(&mut tab, "p.style.display='layout(broken)'; p.offsetHeight"), "17");
}

#[test]
fn available_space_and_percentage_constraints_use_parent_axes() {
    let mut tab = page("https://layout.test/", r#"<!doctype html>
        <style>
          #p { display:layout(fit); width:111px; position:relative }
          #p > div { line-height:0; visibility:hidden }
          span { display:inline-block; height:8px; width:10px }
        </style>
        <div id=p>
          <div id=a>
            <span></span>
            <span style="width:30px"></span>
          </div>
          <div id=b> <span></span> </div>
          <div id=c style="max-width:25px"> <span style="width:30px"></span> </div>
          <div id=d style="min-width:25px"> <span></span> </div>
        </div>"#, r#"
        registerLayout("fit", class {
            async intrinsicSizes() {}
            async layout(children) {
                const childFragments = await Promise.all(children.map(c => c.layoutNextFragment({availableInlineSize:20})));
                return {autoBlockSize:80, childFragments};
            }
        });
    "#);
    load(&mut tab);
    assert_eq!(eval(&mut tab, "[a,b,c,d].map(x => [x.offsetWidth,x.offsetHeight]).join(';')"), "30,16;10,8;25,8;25,8");
}

#[test]
fn normal_children_and_manual_fragment_size() {
    let mut tab = page("https://layout.test/", r#"<!doctype html>
        <div id=p style="display:layout(manual)"><span id=s>a</span><span>b</span></div>"#, r#"
        registerLayout("manual", class {
            static get layoutOptions() { return {childDisplay:"normal", sizing:"manual"}; }
            async intrinsicSizes() { return {minContentSize:12, maxContentSize:30}; }
            async layout(children) {
                const f = await children[0].layoutNextFragment({fixedInlineSize:80});
                return {inlineSize:91, blockSize:children.length * 22, childFragments:[f]};
            }
        });
    "#);
    load(&mut tab);
    assert_eq!(eval(&mut tab, "[getComputedStyle(s).display,p.offsetWidth,p.offsetHeight].join()"), "inline,91,22");
}

#[test]
fn fragment_continuation_and_fractional_sizes() {
    let mut tab = page("https://layout.test/", r#"<!doctype html>
        <div id=p style="display:layout(outer)"><div style="display:layout(parts)"></div></div>"#, r#"
        class Sizing {
            async intrinsicSizes() { return {minContentSize: 1, maxContentSize: 200}; }
        }
        registerLayout("parts", class extends Sizing {
            async layout(children, edges, c, map, token) {
                if (token) return {autoBlockSize:token.data.rest, data:c.blockFragmentationType};
                return {autoBlockSize:11.5, breakToken:{data:{rest:17.25}}};
            }
        });
        registerLayout("outer", class extends Sizing {
            async layout([child]) {
                const opts = {fixedInlineSize:20.125, blockFragmentationType:"column"};
                const a = await child.layoutNextFragment(opts);
                const token = a.breakToken;
                if (!(token instanceof ChildBreakToken) || token.child !== child) throw Error();
                const b = await child.layoutNextFragment(opts, token);
                if (b.data !== "column" || b.breakToken || b.inlineSize !== 20.125) throw Error();
                b.blockOffset = a.blockSize;
                return {autoBlockSize:a.blockSize+b.blockSize, childFragments:[a,b]};
            }
        });
    "#);
    load(&mut tab);
    assert_eq!(eval(&mut tab, "p.getBoundingClientRect().height"), "28.75");
}

#[test]
fn shrink_to_fit_in_a_definite_cross_size() {
    let mut tab = page("https://layout.test/", r#"<!doctype html>
        <div id=p style="display:layout(measure); width:min-content; height:70px">
            <div style="height:25%">
                <canvas width=40 height=20 style="height:100%"></canvas>
            </div>
        </div>"#, r#"
        registerLayout("measure", class {
            async intrinsicSizes([child]) {
                const {minContentSize, maxContentSize} = await child.intrinsicSizes();
                return {minContentSize:minContentSize+maxContentSize, maxContentSize:100};
            }
            async layout() { return {}; }
        });
    "#);
    load(&mut tab);
    assert_eq!(eval(&mut tab, "p.offsetWidth"), "70");
}

#[test]
fn quirks_percentage_height_skips_auto_blocks_but_not_cells_or_stretch() {
    let mut tab = page("https://layout.test/", r#"
        <div style="height:120px">
            <div><div id=p style="display:layout(size); height:25%"></div></div>
            <div><div id=s style="height:stretch"><div style="height:14px"></div></div></div>
            <div style="display:table-cell; height:40px">
                <div><div id=c style="height:50%"></div></div>
            </div>
        </div>"#, r#"
        registerLayout("size", class {
            async intrinsicSizes() { return {minContentSize: 0, maxContentSize: 1}; }
            async layout(children, edges, c) { return {autoBlockSize:c.fixedBlockSize ?? 5}; }
        });
    "#);
    load(&mut tab);
    assert_eq!(eval(&mut tab, "[p.offsetHeight,s.offsetHeight,c.offsetHeight].join()"), "30,14,0");
}
