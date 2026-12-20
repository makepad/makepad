#![forbid(unsafe_code)]
//! CSS Painting API 1: `paint()` as a CSS image, the worklet's global scopes, and what painters
//! draw from a box's size, properties and arguments.

use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, ResourceOp, RuntimeConfig, RuntimeEvent, WebAudioPolicy};
use makepad_web_types::{DisplayItem, FixedTextMeasurer, ImageHandle, PageCommand, PageEvent, PictureRef, Size, WebInputEvent};
use std::collections::HashMap;
use std::time::{Duration, Instant};

const HOME: &str = "https://home.test/";

struct Tab {
    page: PageSession,
    console: Vec<String>,
    pictures: HashMap<ImageHandle, (u32, u32, Vec<u8>)>,
    /// The pictures the last frame shows, in paint order, and how often one was drawn.
    shown: Vec<ImageHandle>,
    drawn: usize,
}

impl Tab {
    /// A page with `body` and `add(code)`, which adds a module of that code to its worklet.
    fn new(body: &str) -> Self { Self::under(None, body) }

    /// The same, its response with the `Content-Security-Policy` `policy`.
    fn under(policy: Option<&str>, body: &str) -> Self {
        let mut mock = MockTransport::default();
        let html = format!("<!DOCTYPE html><script>
            const url = code => URL.createObjectURL(new Blob([code], {{ type: 'text/javascript' }}));
            const add = code => CSS.paintWorklet.addModule(url(code));</script>{body}");
        let mut answer = |path: &str, mime: &str, text: &str| {
            let mut res = RawHttpResponse::new(if mime.is_empty() { 302 } else { 200 }, if mime.is_empty() { "" } else { text }.as_bytes());
            res.headers.push(if mime.is_empty() { ("Location".into(), text.into()) } else { ("Content-Type".into(), mime.into()) });
            res.headers.push(("Access-Control-Allow-Origin".into(), "*".into()));
            if path.is_empty() { res.headers.extend(policy.map(|p| ("Content-Security-Policy".into(), p.into()))); }
            mock.insert("GET", &Url::parse_with_base(path, &Url::parse(HOME).unwrap()).unwrap(), res);
        };
        answer("", "text/html", &html);
        answer("lib/fill.js", "text/javascript", "export const fill = (ctx, size, color) => { ctx.fillStyle = color; ctx.fillRect(0, 0, size.width, size.height); };");
        answer("main.js", "text/javascript", "import { fill } from './lib/fill.js'; registerPaint('fill', class { paint(c, s) { fill(c, s, 'rgb(0, 0, 255)'); } });");
        answer("plain.js", "text/javascript", "export default 1;");
        answer("uses-cdn.js", "text/javascript", "import 'https://cdn.test/plain.js';");
        answer("https://cdn.test/plain.js", "text/javascript", "export default 2;");
        answer("moved.js", "", "https://cdn.test/plain.js");
        let config = RuntimeConfig { web_audio_policy: WebAudioPolicy::AllowAll, ..RuntimeConfig::default() };
        let mut tab = Self { page: PageSession::with_transport(Size::new(800., 600.), config, mock),
            console: Vec::new(), pictures: HashMap::new(), shown: Vec::new(), drawn: 0 };
        tab.send(PageCommand::Navigate { url: HOME.into() });
        tab.idle();
        tab
    }

    fn keep(&mut self, events: Vec<RuntimeEvent>) -> Option<(bool, String)> {
        let mut result = None;
        for event in events {
            match event {
                RuntimeEvent::Page(PageEvent::Console { message, .. }) => self.console.push(message),
                RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => result = Some((ok, value)),
                RuntimeEvent::Resource(ResourceOp::PutImageRgba { handle, width, height, rgba }) => {
                    self.drawn += 1;
                    self.pictures.insert(handle, (width, height, rgba));
                }
                RuntimeEvent::Page(PageEvent::Frame(list)) => {
                    self.shown = list.items.iter().filter_map(|item| match item {
                        DisplayItem::FillImage(image) => match image.picture { PictureRef::Image(handle) => Some(handle), _ => None },
                        _ => None,
                    }).collect();
                }
                _ => {}
            }
        }
        result
    }

    fn send(&mut self, command: PageCommand) -> Option<(bool, String)> {
        let events = self.page.handle_command(command, &mut FixedTextMeasurer);
        self.keep(events)
    }

    fn idle(&mut self) {
        let events = self.page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(3));
        self.keep(events);
    }

    /// Evaluates `source`, then lets what it started finish.
    fn run(&mut self, source: &str) -> String {
        let (ok, value) = self.send(PageCommand::EvalJs { id: 1, source: source.into() }).expect("eval result");
        assert!(ok, "{value} while evaluating {source}");
        self.idle();
        value
    }

    /// Adds a module of `code` and lets the page show what it changes.
    fn add(&mut self, code: &str) { self.settled(&format!("add(`{code}`)")); }

    /// Lets the page run until the promise `source` gives is settled; a rejection is logged.
    fn settled(&mut self, source: &str) {
        self.run(&format!("var settled = false; {source}.catch(e => console.log('failed: ' + e.name)).then(() => settled = true); 0"));
        let until = Instant::now() + Duration::from_secs(5);
        while self.run("settled") != "true" {
            assert!(Instant::now() < until, "{source} is not settled: {:?}", self.console);
            let events = self.page.tick(false, &mut FixedTextMeasurer);
            self.keep(events);
            std::thread::yield_now();
        }
        self.idle();
    }

    /// The shown pictures: their sizes and the colour of their first pixel.
    fn pictures(&self) -> Vec<(u32, u32, [u8; 4])> {
        self.shown.iter().map(|handle| {
            let (width, height, rgba) = &self.pictures[handle];
            (*width, *height, rgba[..4].try_into().unwrap())
        }).collect()
    }
}

/// A painter that fills its image with the property `--color`.
const COLOR: &str = "registerPaint('color', class {
    static get inputProperties() { return ['--color']; }
    paint(ctx, size, style) { ctx.fillStyle = style.get('--color').toString(); ctx.fillRect(0, 0, size.width, size.height); }
});";

#[test]
fn a_paint_function_is_an_image_to_cssom() {
    let mut tab = Tab::new("<style id=s>p { background: no-repeat paint(a, 1px solid, \"x\") red }</style><p id=p style='border-image: paint(b) 3'></p>");
    let read = |tab: &mut Tab, source: &str| tab.run(source);
    assert_eq!(read(&mut tab, "getComputedStyle(p).backgroundImage"), "paint(a, 1px solid, \"x\")");
    assert_eq!(read(&mut tab, "getComputedStyle(p).borderImageSource"), "paint(b)");
    assert_eq!(read(&mut tab, "p.style.borderImageSource"), "paint(b)");
    assert_eq!(read(&mut tab, "s.sheet.cssRules[0].style.backgroundImage"), "paint(a, 1px solid, \"x\")");
    assert_eq!(read(&mut tab, "s.sheet.insertRule('@media all { b { mask-image: paint(c) } }', 1); s.sheet.cssRules[1].cssRules[0].cssText"), "b { mask-image: paint(c); }");
    assert_eq!(read(&mut tab, "s.sheet.cssRules[0].style.backgroundImage = 'paint(d)'; getComputedStyle(p).backgroundImage"), "paint(d)");
    assert_eq!(read(&mut tab, "p.style.maskImage = 'PAINT( m ), none'; p.style.maskImage + p.getAttribute('style').includes('paint(m)')"), "paint(m), nonetrue");
    assert_eq!(read(&mut tab, "p.style.backgroundImage = 'paint()'; p.style.backgroundImage"), "");
    assert_eq!(read(&mut tab, "p.style.setProperty('--x', 'y'); p.style.backgroundImage = 'paint(var(--x), z)'; getComputedStyle(p).backgroundImage"), "paint(y, z)");
    assert_eq!(read(&mut tab, "[CSS.supports('background-image', 'paint(a)'), CSS.supports('(mask-image: paint(a, b))'), CSS.supports('color', 'paint(a)'), CSS.supports('background-image', 'paint(1)')].join()"),
        "true,true,false,false");
    assert!(tab.pictures().is_empty(), "no painter has these names");
}

#[test]
fn a_worklet_takes_modules_only_from_where_its_documents_policy_takes_scripts() {
    const OWN: &str = "script-src 'self' 'unsafe-inline'";
    let meta = format!("<meta http-equiv=content-security-policy content=\"{OWN}\">");
    for (policy, body, expected) in [
        (None, "", "ok,ok,ok,ok,ok"),
        (Some(OWN), "", "ok,AbortError,AbortError,AbortError,AbortError"),
        (Some("default-src 'self'; img-src *"), "", "ok,AbortError,AbortError,AbortError,AbortError"),
        (Some("script-src 'nonce-a' 'strict-dynamic'"), "", "ok,ok,ok,ok,ok"),
        (None, meta.as_str(), "ok,AbortError,AbortError,AbortError,AbortError"),
    ] {
        let mut tab = Tab::under(policy, body);
        let audio = cfg!(feature = "audio").then_some("new OfflineAudioContext(1, 128, 44100).audioWorklet");
        for worklet in ["CSS.paintWorklet"].into_iter().chain(audio) {
            tab.settled(&format!("(async worklet => {{ window.ends = []; for (const url of ['plain.js', 'https://cdn.test/plain.js', 'moved.js', 'uses-cdn.js',
                'data:text/javascript,import \"https://home.test/plain.js\"']) ends.push(await worklet.addModule(url).then(() => 'ok', e => e.name)); }})({worklet})"));
            assert_eq!(tab.run("ends.join()"), expected, "{worklet} under {policy:?} {body}: {:?}", tab.console);
        }
    }
}

#[test]
fn a_scope_checks_paint_classes_and_exposes_only_its_own_globals() {
    let mut tab = Tab::new("<p id=p>");
    assert_eq!(tab.run("[CSS.paintWorklet === CSS.paintWorklet, CSS.paintWorklet instanceof Worklet, typeof registerPaint].join()"), "true,true,undefined");
    tab.add("const tried = f => { try { f(); return 'ok'; } catch (e) { return e.name; } };
        const ok = { paint() {} }, named = extra => Object.assign(class { paint() {} }, extra);
        console.log([() => registerPaint('', named()), () => registerPaint('x'), () => registerPaint('x', {}), () => registerPaint('x', () => {}),
            () => registerPaint('x', class {}), () => registerPaint('x', named({ inputProperties: 4 })), () => registerPaint('x', named({ inputArguments: ['<no>'] })),
            () => registerPaint('x', named({ contextOptions: 'no' })), () => registerPaint('x', named({ inputProperties: ['nothing', '--a', 'COLOR'] })),
            () => registerPaint('x', named())].map(tried).join());
        console.log([typeof window, typeof self, typeof document, typeof fetch, typeof setTimeout, typeof CSSUnitValue, typeof Path2D, typeof HTMLElement,
            devicePixelRatio, globalThis instanceof PaintWorkletGlobalScope, CSS.px(3)].join());
        import('data:text/javascript,0').catch(e => console.log('import: ' + e.name));");
    assert_eq!(tab.console, [
        "TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,ok,InvalidModificationError",
        "undefined,undefined,undefined,undefined,undefined,function,function,undefined,1,true,3px",
        "import: TypeError",
    ]);
    tab.console.clear();
    tab.add("}");
    tab.settled("CSS.paintWorklet.addModule('missing.js')");
    tab.settled("CSS.paintWorklet.addModule('http://:')");
    tab.settled("CSS.paintWorklet.addModule()");
    assert_eq!(tab.console, ["failed: SyntaxError", "failed: AbortError", "failed: SyntaxError", "failed: TypeError"]);
}

#[test]
fn a_painter_draws_again_only_when_what_it_reads_changes() {
    let mut tab = Tab::new("<body style='margin: 0'><div id=a style='width: 40px; height: 20px; background-image: paint(color); --color: rgb(255, 0, 0)'></div>
        <div id=b style='width: 40px; height: 20px; background-image: paint(color); --color: rgb(255, 0, 0)'></div>");
    tab.add(COLOR);
    let (red, green, blue) = ([255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]);
    assert_eq!((tab.pictures(), tab.drawn), (vec![(40, 20, red); 2], 1), "equal inputs share a picture");
    tab.run("b.style.setProperty('--color', 'rgb(0, 255, 0)')");
    assert_eq!((tab.pictures(), tab.drawn), (vec![(40, 20, red), (40, 20, green)], 2));
    tab.run("b.style.color = 'blue'; b.textContent = 'x'");
    assert_eq!(tab.drawn, 2, "the painter reads no colour or content");
    tab.run("a.style.width = '50.4px'");
    assert_eq!((tab.pictures(), tab.drawn), (vec![(50, 20, red), (40, 20, green)], 3));
    // A registration changes what the property computes to.
    tab.run("b.style.setProperty('--color', 'blue'); CSS.registerProperty({ name: '--color', syntax: '<color>', inherits: false, initialValue: 'black' })");
    assert_eq!(tab.pictures()[1], (40, 20, blue));
}

#[test]
fn arguments_are_typed_and_mask_and_border_images_are_painted() {
    let mut tab = Tab::new("<body style='margin: 0'><style>
        #a { width: 10px; height: 10px; --w: 2em; font-size: 8px; background-image: paint(args, var(--w), red), paint(args, red), paint(none) }
        #b { width: 20px; height: 20px; border: 5px solid; border-image: paint(args, 1px, lime) 5 fill }
        #c { width: 30px; height: 10px; background: blue; mask-image: paint(args, 1px, lime) }</style><div id=a></div><div id=b></div><div id=c></div>");
    tab.add("registerPaint('args', class {
        static get inputArguments() { return ['<length>', '*']; }
        constructor() { this.made = true; }
        paint(ctx, size, style, args) {
            console.log([this.made, args.length, args[0].constructor.name, args[0], args[1].constructor.name, size.width, style.size].join());
            ctx.fillStyle = args[1].toString(); ctx.fillRect(0, 0, 100, 100);
        }
    });");
    tab.console.sort();
    assert_eq!(tab.console, ["true,2,CSSUnitValue,16px,CSSUnparsedValue,10,0", "true,2,CSSUnitValue,1px,CSSUnparsedValue,30,0", "true,2,CSSUnitValue,1px,CSSUnparsedValue,30,0"]);
    let mut pictures = tab.pictures();
    pictures.sort();
    pictures.dedup();
    assert_eq!(pictures, [(10, 10, [255, 0, 0, 255]), (30, 10, [0, 255, 0, 255]), (30, 30, [0, 255, 0, 255])]);
}

#[test]
fn a_painter_that_throws_or_differs_between_scopes_draws_nothing() {
    let mut tab = Tab::new("<body style='margin: 0'><div style='width: 10px; height: 10px; background-image: paint(throws), paint(differs), paint(opaque), paint(never)'></div>");
    tab.add("registerPaint('throws', class { paint() { throw new RangeError('no'); } });
        const start = Date.now();
        for (let i = 0; i < 1e7 && Date.now() === start; i++);
        registerPaint('differs', class { static inputProperties = ['--x' + Date.now()]; paint(c) { c.fillRect(0, 0, 10, 10); } });
        registerPaint('never', class { constructor() { throw new RangeError('never'); } paint() {} });
        registerPaint('opaque', class { static contextOptions = { alpha: false }; paint() {} });");
    assert_eq!(tab.pictures(), [(10, 10, [0, 0, 0, 255])]);
    tab.console.sort();
    assert_eq!(tab.console, ["RangeError: never", "RangeError: no"]);
}

#[test]
fn device_pixels_are_below_the_painters_transform() {
    let mut tab = Tab::new("<body style='margin: 0'><div style='width: 10px; height: 10px; background-image: paint(dense)'></div>");
    tab.send(PageCommand::Input(WebInputEvent::Resize { width: 800., height: 600., dpi: 2. }));
    tab.add("registerPaint('dense', class { paint(ctx, size) {
        ctx.setTransform(1, 0, 0, 1, 5, 0); ctx.setTransform(NaN, 0, 0, 1, 0, 0); ctx.shadowBlur = 3;
        const m = ctx.getTransform();
        ctx.rect(0, 0, 2, 2);
        console.log([size.width, devicePixelRatio, m.a, m.e, ctx.shadowBlur, ctx.isPointInPath(6, 1), ctx.isPointInPath(8, 1)].join());
        ctx.shadowBlur = 0; ctx.resetTransform(); ctx.fillStyle = 'lime'; ctx.fillRect(0, 0, 10, 10);
    } });");
    assert_eq!(tab.console, ["10,2,1,5,3,true,false"]);
    let (_, _, rgba) = &tab.pictures[&tab.shown[0]];
    assert_eq!((tab.pictures()[0].0, &rgba[rgba.len() - 4..]), (20, &[0, 255, 0, 255][..]));
}

#[test]
fn each_document_has_its_own_worklet() {
    let mut tab = Tab::new("<body style='margin: 0'><div style='width: 10px; height: 10px; background-image: paint(fill)'></div>
        <iframe id=f srcdoc=\"<body style='margin: 0'><div style='width: 12px; height: 12px; background-image: paint(fill)'></div>\"></iframe>");
    tab.settled("CSS.paintWorklet.addModule('main.js')");
    assert_eq!(tab.pictures(), [(10, 10, [0, 0, 255, 255])], "the frame's worklet has no painter");
    assert_eq!(tab.run("f.contentWindow.CSS.paintWorklet === CSS.paintWorklet"), "false");
    tab.settled("f.contentWindow.eval('CSS.paintWorklet.addModule(`main.js`)')");
    assert_eq!(tab.pictures(), [(10, 10, [0, 0, 255, 255]), (12, 12, [0, 0, 255, 255])]);
}

#[test]
fn a_filter_measures_em_by_the_font_of_its_context() {
    let mut tab = Tab::new("<body style='margin: 0'><style>div { width: 40px; height: 40px }</style>
        <div style='background-image: paint(em)'></div><div style='background-image: paint(px)'></div>");
    assert_eq!(tab.run("const drawn = (...set) => {
            const c = document.createElement('canvas').getContext('2d');
            for (const [name, value] of set) c[name] = value;
            c.fillRect(10, 10, 20, 20);
            return c.getImageData(0, 0, 40, 40).data.join();
        };
        const px = n => drawn(['filter', `blur(${n}px)`]);
        [drawn(['filter', 'blur(.2em)']) === px(2), drawn(['font', '20px serif'], ['filter', 'blur(.2em)']) === px(4),
            drawn(['filter', 'blur(.2em)'], ['font', '20px serif']) === px(4), px(2) === px(4)].join()"), "true,true,true,false");
    tab.add("for (const unit of ['em', 'px']) registerPaint(unit, class { paint(c) {
        c.filter = unit === 'em' ? 'blur(.25em)' : 'blur(4px)'; c.fillRect(10, 10, 20, 20);
    } });");
    let [em, px] = tab.shown[..] else { panic!("{:?}", tab.shown) };
    assert!(em != px && tab.pictures[&em] == tab.pictures[&px], "the initial font is 16px");
}
