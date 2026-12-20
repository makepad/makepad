#![forbid(unsafe_code)]
//! Filter Effects interfaces, the CSS Custom Highlight API and CSS Font Loading descriptors.

use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(3);
const HOME: &str = "https://home.test/";

fn page_with(body: &str) -> PageSession {
    let mut mock = MockTransport::default();
    let mut res = RawHttpResponse::new(200, body.as_bytes());
    res.headers.push(("Content-Type".into(), "text/html".into()));
    mock.insert("GET", &Url::parse(HOME).unwrap(), res);
    let mut page = PageSession::with_transport(Size::new(800., 600.), RuntimeConfig::default(), mock);
    page.handle_command(PageCommand::Navigate { url: HOME.into() }, &mut FixedTextMeasurer);
    page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
    page
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let command = PageCommand::EvalJs { id: 1, source: source.into() };
    let value = page.handle_command(command, &mut FixedTextMeasurer).into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
            assert!(ok, "{value} while evaluating {source}");
            Some(value)
        }
        _ => None,
    });
    value.expect("eval result")
}

fn wait_for(page: &mut PageSession, source: &str, expected: &str) {
    let until = Instant::now() + WAIT;
    loop {
        let value = eval(page, source);
        if value == expected { return; }
        assert!(Instant::now() < until, "{source} is {value}, not {expected}");
        page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_millis(20));
    }
}

#[test]
fn filter_primitives_are_interfaces_with_reflected_animated_attributes() {
    let mut page = page_with("<svg><filter id=f><feGaussianBlur id=b stdDeviation='2 3' edgeMode=wrap />\
        <feFuncA id=fa type=gamma tableValues='1 2'/><feTurbulence id=t numOctaves=4 type=fractalNoise /></filter></svg>");
    let result = eval(&mut page, r#"(() => {
        const bad = [];
        const check = (ok, label) => { if (!ok) bad.push(label); };
        check(f instanceof SVGFilterElement && b instanceof SVGFEGaussianBlurElement && fa instanceof SVGFEFuncAElement, 'tags');
        check(Object.getPrototypeOf(SVGFEFuncAElement) === SVGComponentTransferFunctionElement, 'func parent');
        check(Object.getPrototypeOf(SVGFilterElement) === SVGElement, 'filter parent');
        check(b.stdDeviationX.baseVal === 2 && b.stdDeviationY.baseVal === 3, 'pair');
        b.stdDeviationY.baseVal = 5;
        check(b.getAttribute('stdDeviation') === '2 5', 'pair write ' + b.getAttribute('stdDeviation'));
        b.setStdDeviation(1, 4);
        check(b.getAttribute('stdDeviation') === '1 4', 'setStdDeviation');
        check(b.edgeMode instanceof SVGAnimatedEnumeration && b.edgeMode.baseVal === SVGFEGaussianBlurElement.SVG_EDGEMODE_WRAP, 'edge mode');
        check(b.in1 instanceof SVGAnimatedString && b.in1 === b.in1, 'same object');
        b.in1.baseVal = 'SourceAlpha';
        check(b.getAttribute('in') === 'SourceAlpha' && b.in1.animVal === 'SourceAlpha', 'in1');
        check(fa.type.baseVal === SVGComponentTransferFunctionElement.SVG_FECOMPONENTTRANSFER_TYPE_GAMMA, 'transfer type');
        check(fa.slope.baseVal === 1 && fa.tableValues.baseVal.numberOfItems === 2 && fa.tableValues.baseVal.getItem(1).value === 2, 'values');
        fa.tableValues.baseVal.appendItem(fa.tableValues.baseVal.getItem(0));
        check(fa.getAttribute('tableValues') === '1 2 1', 'list append');
        check(t.numOctaves.baseVal === 4 && t.type.baseVal === 1 && t.seed.baseVal === 0, 'turbulence');
        b.setAttribute('x', '10%'); b.setAttribute('width', '2in');
        check(b.x instanceof SVGAnimatedLength && b.x.baseVal.unitType === SVGLength.SVG_LENGTHTYPE_PERCENTAGE, 'length unit');
        check(b.width.baseVal.value === 192 && b.width.baseVal.valueAsString === '2in', 'length value');
        b.width.baseVal.convertToSpecifiedUnits(SVGLength.SVG_LENGTHTYPE_PX);
        check(b.getAttribute('width') === '192px', 'convert');
        let threw = false;
        try { Object.getOwnPropertyDescriptor(SVGFEGaussianBlurElement.prototype, 'in1').get.call({}); } catch (e) { threw = e instanceof TypeError; }
        check(threw, 'brand check');
        threw = false;
        try { Object.getOwnPropertyDescriptor(SVGFEGaussianBlurElement.prototype, 'in1').get.call(t); } catch (e) { threw = e instanceof TypeError; }
        check(threw, 'wrong element');
        threw = false;
        try { b.edgeMode.baseVal = 9; } catch (e) { threw = e instanceof TypeError; }
        check(threw, 'enum range');
        return bad.join('|') || 'ok';
    })()"#);
    assert_eq!(result, "ok");
}

#[test]
fn highlight_is_a_setlike_and_the_registry_a_maplike_that_ignore_tampering() {
    let mut page = page_with("<p id=p>0123456789</p>");
    let result = eval(&mut page, r#"(() => {
        const bad = [];
        const check = (ok, label) => { if (!ok) bad.push(label); };
        const range = new Range(), other = new StaticRange({ startContainer: p, endContainer: p, startOffset: 0, endOffset: 0 });
        Set.prototype.add = Set.prototype.has = Set.prototype.forEach = () => { throw new Error('tampered'); };
        Map.prototype.set = Map.prototype.get = Map.prototype.forEach = () => { throw new Error('tampered'); };
        const h = new Highlight(range);
        check(h.size === 1 && h.has(range) && h.add(other) === h && h.size === 2, 'setlike');
        const seen = [];
        h.forEach((value, key, self) => { seen.push(value === key && self === h); if (seen.length === 1) h.add(new Range()); });
        check(seen.length === 3 && seen.every(Boolean), 'forEach sees additions ' + seen.length);
        check(h.priority === 0 && h.type === 'highlight', 'defaults');
        h.priority = 7; h.type = 'spelling-error'; h.type = 'nonsense';
        check(h.priority === 7 && h.type === 'spelling-error', 'attributes');
        let threw = false;
        try { h.add({}); } catch (e) { threw = e instanceof TypeError; }
        check(threw, 'add a non-range');
        check(Object.getPrototypeOf(CSS.highlights) === HighlightRegistry.prototype && CSS.highlights === CSS.highlights, 'registry');
        check(CSS.highlights.set('a', h) === CSS.highlights && CSS.highlights.get('a') === h && CSS.highlights.size === 1, 'maplike');
        CSS.highlights.set('b', new Highlight());
        CSS.highlights.set('a', new Highlight());
        check([...CSS.highlights.keys()].join() === 'a,b', 'order kept on replace');
        threw = false;
        try { CSS.highlights.set('c', {}); } catch (e) { threw = e instanceof TypeError; }
        check(threw, 'set a non-highlight');
        check(CSS.highlights.highlightsFromPoint(-1, -1).length === 0 && CSS.highlights.highlightsFromPoint(5000, 5).length === 0, 'outside');
        threw = false;
        try { CSS.highlights.highlightsFromPoint('x', 1); } catch (e) { threw = e instanceof TypeError; }
        check(threw, 'float conversion');
        try { new HighlightRegistry(); check(false, 'illegal constructor'); } catch (e) { check(e instanceof TypeError, 'illegal'); }
        return bad.join('|') || 'ok';
    })()"#);
    assert_eq!(result, "ok");
}

#[test]
fn font_face_descriptors_validate_normalise_and_alias() {
    let mut page = page_with("<p>x</p>");
    let result = eval(&mut page, r#"(() => {
        const bad = [];
        const check = (ok, label) => { if (!ok) bad.push(label); };
        const src = 'url(/f.woff2)';
        const face = new FontFace('Plain', src, { unicodeRange: 'U+0020-007F, U+26', featureSettings: "'liga' 1, \"smcp\" off",
            variationSettings: "'wght' 850", ascentOverride: '50%', stretch: 'condensed' });
        check(face.unicodeRange === 'U+20-7F, U+26', 'unicodeRange ' + face.unicodeRange);
        check(face.featureSettings === '"liga", "smcp" 0', 'features ' + face.featureSettings);
        check(face.variationSettings === '"wght" 850', 'variations');
        check(face.ascentOverride === '50%' && face.descentOverride === 'normal' && face.sizeAdjust === '100%', 'metrics');
        check(face.width === 'condensed' && face.stretch === 'condensed', 'alias');
        check(new FontFace('w', src, { width: 'expanded', stretch: 'condensed' }).stretch === 'expanded', 'width wins');
        face.width = '125%';
        check(face.stretch === '125%', 'width setter');
        let name = '';
        try { face.sizeAdjust = '-1%'; } catch (e) { name = e.name; }
        check(name === 'SyntaxError' && face.sizeAdjust === '100%', 'size-adjust rejected');
        name = '';
        try { face.lineGapOverride = '10px'; } catch (e) { name = e.name; }
        check(name === 'SyntaxError', 'line gap rejected');
        check(new FontFace('bad', src, { descentOverride: '-5%' }).status === 'error', 'invalid at construction');
        for (const raw of ['sans-serif', 'a  b', ' a b', 'a 1', '']) {
            const quoted = new FontFace(raw, src);
            check(quoted.status === 'unloaded' && quoted.family === '"' + raw + '"', 'family ' + raw);
        }
        check(new FontFace('Open Sans', src).family === 'Open Sans', 'plain family');
        check(face.features instanceof FontFaceFeatures && face.features === face.features, 'features');
        check(face.variations.size === 0 && face.palettes.length === 0, 'empty metadata');
        const own = (proto, name) => Object.getOwnPropertyDescriptor(proto, name);
        check(own(FontFaceVariations.prototype, 'size').get !== own(Set.prototype, 'size').get
            && ['has', 'forEach'].every(n => FontFaceVariations.prototype[n] !== Set.prototype[n]), 'own setlike members');
        let seen = 0;
        face.variations.forEach(() => seen++);
        check(face.variations.has('wght') === false && seen === 0, 'setlike members work');
        const event = new FontFaceSetLoadEvent('x', { fontfaces: [face] });
        check(event instanceof Event && event.fontfaces.length === 1 && event.fontfaces[0] === face
            && Object.isFrozen(event.fontfaces) && event.fontfaces === event.fontfaces, 'load event');
        check(new FontFaceSetLoadEvent('y').fontfaces.length === 0, 'empty load event');
        return bad.join('|') || 'ok';
    })()"#);
    assert_eq!(result, "ok");
}

#[test]
fn the_set_fires_load_events_after_the_load_promises_settle() {
    let mut page = page_with("<p>x</p>");
    eval(&mut page, r#"window.log = [];
        const face = new FontFace('missing', 'url(/missing.woff2)');
        document.fonts.add(face);
        face.load().catch(() => {}).then(() => document.fonts.addEventListener('loadingerror', e => {
            log.push('error:' + e.fontfaces.length + ':' + (e.fontfaces[0] === face) + ':' + (e instanceof FontFaceSetLoadEvent));
        }));
        'queued'"#);
    wait_for(&mut page, "log.join()", "error:1:true:true");
}

#[test]
fn filter_interfaces_are_absent_from_workers() {
    let mut page = page_with("<p>x</p>");
    eval(&mut page, r#"window.seen = 'pending';
        const source = "postMessage([typeof SVGFEBlendElement, typeof Highlight, typeof FontFace, typeof FontFaceSetLoadEvent].join())";
        const worker = new Worker(URL.createObjectURL(new Blob([source])));
        worker.onmessage = e => { seen = e.data; };
        'started'"#);
    wait_for(&mut page, "seen", "undefined,undefined,function,function");
}
