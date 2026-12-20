#![forbid(unsafe_code)]
//! Used values that script reads or a pointer meets: what is at a point, which color scheme a
//! document prefers, where a box on an SVG path is, and how list boxes and text fields scroll.

use makepad_web_net::{NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size, WebInputEvent};
use std::time::Duration;

struct Tab(PageSession);

impl Tab {
    fn new(css: &str, body: &str) -> Self {
        let mut page = PageSession::new(Size::new(800.0, 600.0), RuntimeConfig::default());
        let html = format!("<!DOCTYPE html><style>body{{margin:0}}{css}</style><body>{body}</body>");
        page.handle_command(PageCommand::LoadHtml { base_url: "https://used.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
        let mut tab = Self(page);
        tab.rest();
        tab
    }

    fn eval(&mut self, source: &str) -> String {
        let events = self.0.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
        events.into_iter().find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => Some(if ok { value } else { panic!("{source}: {value}") }),
            _ => None,
        }).expect("an eval result")
    }

    fn rest(&mut self) {
        for _ in 0..4 { self.0.advance_time(Duration::from_millis(50), true, &mut FixedTextMeasurer); }
    }

    /// Runs the frames the page asks for.
    fn idle(&mut self) {
        for _ in 0..10 {
            if !self.0.has_pending_raf() { return; }
            self.0.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
        }
        panic!("the page never comes to rest");
    }

    fn press(&mut self, x: f32, y: f32) {
        for input in [WebInputEvent::MouseDown { x, y, button: 0, clicks: 1 }, WebInputEvent::MouseUp { x, y, button: 0 }] {
            self.0.handle_command(PageCommand::Input(input), &mut FixedTextMeasurer);
        }
    }

    fn key(&mut self, key: &str) {
        let input = WebInputEvent::KeyDown { key: key.into(), code: key.into(), shift: false, ctrl: false, alt: false, meta: false };
        self.0.handle_command(PageCommand::Input(input), &mut FixedTextMeasurer);
    }

    /// The ids of the elements at a point, topmost first, or the names of those without one.
    fn at(&mut self, x: u32, y: u32) -> String {
        self.eval(&format!("document.elementsFromPoint({x}, {y}).map(e => e.id || e.localName).join(' ')"))
    }

    fn top(&mut self, x: u32, y: u32) -> String {
        self.eval(&format!("(e => e.id || e.localName)(document.elementFromPoint({x}, {y}))"))
    }
}

#[test]
fn elements_from_point_lists_each_box_in_paint_order() {
    let mut tab = Tab::new(
        "#under,#over{position:absolute;left:0;top:0;width:100px;height:100px}
         #under::before{content:'';position:absolute;z-index:9;left:50px;top:50px;width:50px;height:50px}
         #clip{position:absolute;left:200px;top:0;width:50px;height:50px;overflow:hidden}
         #wide{width:200px;height:20px}
         #round{position:absolute;left:400px;top:0;width:100px;height:100px;border-radius:50%}",
        "<div id=under></div><div id=over></div><div id=clip><div id=wide></div></div><div id=round></div>");
    assert_eq!(tab.at(60, 60), "under over under html", "the pseudo-element's box stands for its element");
    assert_eq!(tab.at(10, 10), "over under html");
    assert_eq!(tab.at(210, 10), "wide clip html");
    assert_eq!(tab.at(300, 10), "html", "what overflow clips is not there");
    assert_eq!((tab.top(402, 2).as_str(), tab.top(450, 2).as_str()), ("html", "round"));
}

#[test]
fn fragments_planes_and_clip_paths_are_hit_as_they_are_painted() {
    let mut tab = Tab::new(
        "#line{width:100px;font:20px/60px monospace}
         #line span{border-radius:20px;padding:10px;background:red}
         #scene{position:absolute;left:0;top:200px;width:100px;height:100px;transform-style:preserve-3d;perspective:500px}
         #scene div{position:absolute;width:100px;height:100px}
         #near{transform:translateZ(50px)} #far{transform:translateZ(-50px)}
         #card{position:absolute;left:300px;top:200px;width:100px;height:100px;transform-style:preserve-3d;transform:rotateY(180deg)}
         #card>div{position:absolute;width:100%;height:100%;backface-visibility:hidden} #facing{transform:rotateY(180deg)}
         #boxed,#sized{position:absolute;top:400px;width:100px;height:100px}
         #boxed{left:0;clip-path:url(#unit)} #sized{left:200px;clip-path:url(#user)}
         #inner{height:100px}",
        "<div id=line><span id=s>aaaa bbbb</span></div>
         <div id=scene><div id=near></div><div id=far></div></div>
         <div id=card><div id=facing></div><div id=away><p id=on style='margin:0;height:100px'></p></div></div>
         <div id=boxed><div id=inner></div></div><div id=sized></div>
         <svg width=0 height=0 style='position:absolute'>
           <clipPath id=half clipPathUnits=objectBoundingBox><rect width=1 height=.5 /></clipPath>
           <clipPath id=unit clipPathUnits=objectBoundingBox clip-path='url(#half)'><circle cx=.5 cy=.5 r=.5 /></clipPath>
           <clipPath id=user transform='translate(50)'><path d='M0 0H50V100H0z' /></clipPath>
         </svg>");
    let corner = tab.eval("(r => [r.left + 1, r.top + 1].map(Math.floor))(s.getClientRects()[0]).join()");
    let (x, y) = corner.split_once(',').unwrap();
    assert_eq!(tab.top(x.parse().unwrap(), y.parse().unwrap()), "line", "outside the corner of the first fragment");
    assert_eq!(tab.at(50, 250), "near scene far html", "planes are in the order of their depth");
    assert_eq!(tab.at(350, 250), "on facing card html", "the box turned away is missed, what is in it is not");
    tab.eval("document.getElementById('on').remove()");
    assert_eq!(tab.at(350, 250), "facing card html");
    assert_eq!(tab.at(50, 420), "inner boxed html");
    assert_eq!((tab.top(5, 405).as_str(), tab.top(50, 480).as_str()), ("html", "html"), "outside the circle, and the clip of the clip");
    assert_eq!((tab.top(225, 450).as_str(), tab.top(275, 450).as_str()), ("html", "sized"));
}

#[test]
fn clips_inside_an_svg_take_every_kind_of_shape() {
    let mut tab = Tab::new("",
        "<svg id=svg width=800 height=200 style='display:block'>
           <clipPath id=letters><text x='0 75' y=50 font-size=25>MM</text></clipPath>
           <clipPath id=loop clip-path='url(#loop)'><rect width=800 height=200 clip-path='url(#loop)' /></clipPath>
           <rect id=text width=100 height=100 clip-path='url(#letters)' />
           <rect id=filled x=100 width=100 height=100 stroke=red stroke-width=20 style='clip-path:inset(10px) fill-box' />
           <rect id=stroked x=300 y=50 width=100 height=100 stroke=red stroke-width=20 style='clip-path:inset(5px)' />
           <rect id=path x=500 width=100 height=100 clip-path=\"path('M0,0L100,0L0,100Z')\" />
           <rect id=self x=700 width=100 height=100 clip-path='url(#loop)' />
         </svg>");
    assert_eq!([2, 35, 80].map(|x| tab.top(x, 45)), ["text", "svg", "text"]);
    assert_eq!([(105, 50), (115, 50), (195, 50)].map(|(x, y)| tab.top(x, y)), ["svg", "filled", "svg"]);
    assert_eq!([(292, 100), (297, 100), (408, 100)].map(|(x, y)| tab.top(x, y)), ["svg", "stroked", "svg"]);
    assert_eq!([(520, 20), (590, 90)].map(|(x, y)| tab.top(x, y)), ["path", "svg"]);
    assert_eq!(tab.top(750, 50), "self", "a clip in a cycle clips nothing");
}

#[test]
fn elements_without_a_box_of_their_own_take_focus() {
    let mut tab = Tab::new("button,div{display:contents} #gone{display:none}",
        "<button id=b>x</button><div id=d tabindex=0></div><div id=gone><button id=inside></button></div>");
    let focused = tab.eval("[b, d, inside].map(e => { document.activeElement.blur(); e.focus(); return document.activeElement.id }).join()");
    assert_eq!(focused, "b,d,");
}

#[test]
fn a_frame_prefers_the_color_scheme_of_its_element() {
    let inner = "<iframe id=in srcdoc='<p>'></iframe><style>@media (prefers-color-scheme: dark) { p { width: 1px } }</style><p>";
    let mut tab = Tab::new("", &format!("<iframe id=out srcdoc=\"{inner}\"></iframe>"));
    tab.eval("window.dark = w => w.matchMedia('(prefers-color-scheme: dark)').matches; \
        window.all = () => [window, out.contentWindow, out.contentDocument.getElementById('in').contentWindow].map(w => +dark(w)).join(''); \
        window.width = () => out.contentWindow.getComputedStyle(out.contentDocument.querySelector('p')).width == '1px'; 0");
    assert_eq!(tab.eval("all()"), "000");
    assert_eq!(tab.eval("out.style.colorScheme = 'dark'; width() + all()"), "true011", "an inner frame follows too");
    assert_eq!(tab.eval("out.contentDocument.getElementById('in').style.colorScheme = 'light'; all()"), "010");
    assert_eq!(tab.eval("out.style.colorScheme = 'light dark'; width() + all()"), "false000");
    tab.0.handle_command(PageCommand::SetDarkMode(true), &mut FixedTextMeasurer);
    assert_eq!(tab.eval("width() + all()"), "true110");
}

#[test]
fn a_page_that_supports_one_color_scheme_prefers_it() {
    let mut tab = Tab::new("", "<iframe id=frame srcdoc='<p>'></iframe>");
    tab.eval("window.q = matchMedia('(prefers-color-scheme: dark)'); window.told = []; q.onchange = e => told.push(e.matches); \
        window.meta = document.createElement('meta'); meta.name = 'color-scheme'; meta.content = 'dark'; document.head.append(meta); 0");
    assert_eq!(tab.eval("q.matches + ' ' + frame.contentWindow.matchMedia('(prefers-color-scheme: dark)').matches"), "true true");
    for (content, dark) in [("light", "false"), ("only dark", "true"), ("light dark", "false"), ("normal dark", "false"), ("", "false")] {
        tab.rest();
        assert_eq!(tab.eval(&format!("meta.content = '{content}'; q.matches")), dark, "{content:?}");
    }
    tab.rest();
    assert_eq!(tab.eval("told.join()"), "true,false,true,false");
}

#[test]
fn a_motion_path_names_a_shape_of_the_page() {
    let mut tab = Tab::new(
        "svg,div{position:absolute;left:0;top:0} div{width:20px;height:20px}
         div,#shape{offset-path:url('#line');offset-anchor:0 0;offset-rotate:0deg;offset-distance:100%}
         #around{offset-path:url('https://used.test/#ring')}",
        "<svg width=400 height=400><path id=line d='M20 30H120' /><rect id=ring x=5 y=6 width=100 height=100 />
           <rect id=shape width=20 height=20 transform='scale(2)' /><g id=group /></svg><div id=mover></div><div id=around></div>");
    tab.eval("window.places = () => [mover, around, shape].map(e => e.getBoundingClientRect()).map(r => [r.x, r.y].map(Math.round).join()).join(' '); 0");
    assert_eq!(tab.eval("places()"), "120,30 5,6 120,30", "a closed path ends where it starts");
    assert_eq!(tab.eval("line.setAttribute('d', 'M0 0V50'); places()"), "0,50 5,6 0,50", "what follows a shape moves with it");
    assert_eq!(tab.eval("mover.style.offsetDistance = shape.style.offsetDistance = '50%'; shape.style.offsetRotate = 'auto'; places()"), "0,25 5,6 -40,25");
    assert_eq!(tab.eval("mover.style.offsetPath = 'url(\"#group\")'; around.style.offsetPath = 'url(\"#gone\")'; places()"), "0,0 0,0 -40,25");
    assert!(tab.eval("getComputedStyle(mover).offsetPath").contains("#group"));
}

#[test]
fn a_list_box_scrolls_and_picks_its_options() {
    let mut tab = Tab::new(
        "select{display:block;font:10px/20px monospace;border:0;padding:0}",
        "<select id=list size=3><option>one<option>two<option disabled>three<optgroup label=more><option>four</optgroup><option>five</select>");
    tab.eval("window.told = []; list.onchange = () => told.push(list.value); \
        window.state = () => [list.value, list.scrollLeft, list.scrollTop].join(' '); 0");
    assert_eq!(tab.eval("[list.clientHeight, list.scrollHeight, list.scrollWidth == list.clientWidth, list.value].join()"), "60,120,true,");
    for (y, state) in [(30.0, "two 0 0"), (50.0, "two 0 0")] {
        tab.press(5.0, y);
        assert_eq!(tab.eval("state()"), state, "pressed at {y}");
    }
    for (key, state) in [("ArrowDown", "four 0 40"), ("End", "five 0 60"), ("ArrowDown", "five 0 60"), ("ArrowUp", "four 0 60"), ("Home", "one 0 0")] {
        tab.key(key);
        assert_eq!(tab.eval("state()"), state, "{key}");
    }
    assert_eq!(tab.eval("told.join()"), "two,four,five,four,one", "only a pick that changes something tells");
    assert_eq!(tab.eval("list.style.writingMode = 'vertical-rl'; [list.clientWidth, list.scrollWidth, list.scrollHeight == list.clientHeight].join()"), "60,120,true");
    for (key, state) in [("ArrowRight", "one 0 0"), ("ArrowLeft", "two 0 0"), ("ArrowLeft", "four -40 0")] {
        tab.key(key);
        assert_eq!(tab.eval("state()"), state, "{key}");
    }
}

#[test]
fn a_list_box_follows_its_options() {
    let mut tab = Tab::new(
        "select{display:block;font:10px/20px monospace;border:0;padding:0}",
        "<select id=list multiple><option>one<option>two<option selected>three</select><p id=next>");
    tab.eval("window.width = list.clientWidth; 0");
    let picked = |tab: &mut Tab| tab.0.paint_tree().nodes.iter().filter(|n| n.style.box_style.paint.background_color.a == 102).count();
    assert_eq!((tab.eval("list.clientHeight"), picked(&mut tab)), ("80".into(), 1), "four rows without a size");
    assert_eq!((tab.eval("list.options[0].selected = list.options[1].selected = true; list.clientHeight"), picked(&mut tab)), ("80".into(), 3));
    assert_eq!((tab.eval("list.selectedIndex = -1; list.clientHeight"), picked(&mut tab)), ("80".into(), 0));
    assert_eq!(tab.eval("list.options[1].text = 'two and more'; list.clientWidth > width && list.scrollWidth == list.clientWidth"), "true");
    assert_eq!(tab.eval("list.options[1].remove(); list.clientWidth == width"), "true");
    assert_eq!(tab.eval("list.size = 2; list.options[0].style.lineHeight = '30px'; [list, ...list.options].map(e => e.offsetHeight).join()"), "60,30,20", "as high as the highest row asks");
    assert_eq!(tab.eval("list.options[0].style.display = 'none'; list.clientHeight"), "40");
}

#[test]
fn a_contained_list_box_is_sized_without_its_options() {
    let mut tab = Tab::new(
        "select{display:block;font:10px/20px monospace;border:0;padding:0} option{line-height:30px}",
        "<select id=list multiple><option>one</select>");
    tab.eval("window.size = css => { list.style = css; return [list.clientWidth > 4 ? 'wide' : list.clientWidth, list.clientHeight].join() }; 0");
    assert_eq!(tab.eval("size('')"), "wide,120");
    assert_eq!(tab.eval("size('contain:size')"), "0,80");
    assert_eq!(tab.eval("size('contain:inline-size')"), "0,120");
    assert_eq!(tab.eval("size('contain:size;contain-intrinsic-size:3px 50px')"), "3,50");
    assert_eq!(tab.eval("size('content-visibility:hidden')"), "0,80");
    assert_eq!(tab.eval("size('content-visibility:hidden;contain-intrinsic-size:3px 50px')"), "3,50");
    assert_eq!(tab.eval("size('content-visibility:hidden;width:max-content;height:max-content;contain-intrinsic-height:50px')"), "0,50");
    assert_eq!(tab.eval("list.textContent = ''; size('padding:2px')"), "4,84", "its own padding is no part of a row");
}

#[test]
fn what_scrolls_with_its_anchor_is_met_where_it_shows() {
    let mut tab = Tab::new(
        "#scroller{overflow:hidden;width:100px;height:100px} #anchor{anchor-name:--a;width:50px;height:50px;margin:200px 0} \
         #tip{position:absolute;position-anchor:--a;position-area:right;width:40px;height:40px}",
        "<div id=scroller><div id=anchor></div></div><div id=tip></div>");
    tab.eval("scroller.scrollTop = 200; 0");
    tab.rest();
    assert_eq!(tab.eval("window.at = tip.getBoundingClientRect(); [at.left, at.top < 100].join()"), "50,true");
    assert_eq!(tab.eval("[1, 39, 41].map(d => document.elementFromPoint(at.left + d, at.top + 1).id).join()"), "tip,tip,scroller");
}

/// Answers every request with the same style sheet.
struct OneSheet(&'static str);

impl NetTransport for OneSheet {
    fn round_trip(&self, _: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> {
        let mut response = RawHttpResponse::new(200, self.0.as_bytes().to_vec());
        response.headers.push(("Content-Type".into(), "text/css".into()));
        Ok(response)
    }
}

#[test]
fn a_registered_property_resolves_its_urls_against_its_sheet() {
    let sheet = OneSheet("@property --ruled { syntax: '<url>'; inherits: true; initial-value: url(x) }
        #at { --late: url(a.png); --ruled: url('a.png'); --plain: url(a.png); --text: 'a.png'; --both: var(--late), var(--plain) }");
    let mut tab = Tab(PageSession::with_transport(Size::new(800.0, 600.0), RuntimeConfig::default(), sheet));
    let html = "<!DOCTYPE html><link rel=stylesheet href=/css/main.css><p id=at><b id=inner></b></p>".to_owned();
    tab.0.handle_command(PageCommand::LoadHtml { base_url: "https://used.test/p/".into(), html }, &mut FixedTextMeasurer);
    tab.0.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(2));
    tab.eval("window.url = (e, name) => { e.style.backgroundImage = `var(${name})`; return getComputedStyle(e).backgroundImage }; 0");
    assert_eq!(tab.eval("url(at, '--late')"), "url(\"https://used.test/p/a.png\")", "not registered");
    assert_eq!(tab.eval("url(inner, '--ruled')"), "url(\"https://used.test/css/a.png\")");
    tab.eval("CSS.registerProperty({ name: '--late', syntax: '<url>', inherits: false, initialValue: 'url(x)' }); 0");
    assert_eq!(tab.eval("url(at, '--late')"), "url(\"https://used.test/css/a.png\")");
    assert_eq!(tab.eval("url(at, '--both')"), "url(\"https://used.test/css/a.png\"), url(\"https://used.test/p/a.png\")");
    assert_eq!(tab.eval("document.styleSheets[0].cssRules[1].style.getPropertyValue('--late')"), "url(a.png)", "the sheet keeps its text");
}

#[test]
fn the_marker_of_what_was_shown_is_the_active_one() {
    let mut tab = Tab::new(
        "#s{width:300px;height:100px;overflow:auto;display:flex;scroll-marker-group:before tabs} #s::scroll-marker-group{display:flex;height:20px}
         #s>*{flex:none;width:100px;height:50px;margin:0} .m::scroll-marker{content:'';width:20px;height:20px;background:red}
         .m::scroll-marker:target-current{background:lime} .m::scroll-marker:focus{opacity:.5}",
        "<div id=s><p class=m id=a></p><p class=m id=b></p><p class=m id=c></p><p class=m id=d></p><p class=m id=e><i id=in></i></p><p id=x></p><p class=m id=f></p></div>");
    tab.eval("window.having = (name, value) => [...document.querySelectorAll('.m')].filter(e => getComputedStyle(e, '::scroll-marker')[name] == value).map(e => e.id).join(); \
        window.state = () => having('backgroundColor', 'rgb(0, 255, 0)') + ' ' + having('opacity', '0.5'); 0");
    assert_eq!(tab.eval("state()"), "a ");
    for (shown, current) in [("e", "e "), ("document.getElementById('in')", "e "), ("x", "e "), ("f", "f ")] {
        tab.eval(&format!("s.scrollLeft = 0; {shown}.scrollIntoView(); 0"));
        tab.rest();
        assert_eq!(tab.eval("state()"), current, "{shown}");
    }
    tab.eval("s.scrollLeft = 0; d.scrollIntoView({ behavior: 'smooth' }); 0");
    for _ in 0..40 {
        assert_eq!(tab.eval("state()"), "d ", "not what the scroll passes");
        tab.0.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    }
    tab.press(10.0, 10.0);
    tab.rest();
    assert_eq!(tab.eval("state()"), "a a", "a pressed tab has the focus");
    assert_eq!(tab.eval("s.scrollLeft = 200; state()"), "c c", "which follows the active one");
    tab.key("ArrowRight");
    assert_eq!(tab.eval("state()"), "d d");
    tab.eval("s.style.writingMode = 'vertical-rl'; 0");
    tab.rest();
    for (key, state) in [("Home", "a a"), ("ArrowRight", "f f"), ("ArrowLeft", "a a"), ("ArrowDown", "b b"), ("ArrowUp", "a a")] {
        tab.key(key);
        assert_eq!(tab.eval("state()"), state, "{key} in vertical-rl");
    }
}

#[test]
fn a_margin_resolves_by_its_logical_name() {
    let mut tab = Tab::new(
        ".box{width:100px;height:100px} .up{writing-mode:vertical-rl} p{width:50px;height:50px;margin:10px}",
        "<div class=box><p id=across style='margin-inline:auto'></p></div><div class='box up'><p id=down style='margin-inline:auto'></p></div>");
    tab.eval("window.read = e => ['Top', 'Right', 'Bottom', 'Left', 'BlockStart', 'BlockEnd', 'InlineStart', 'InlineEnd'].map(side => parseFloat(getComputedStyle(e)['margin' + side])).join(); 0");
    assert_eq!(tab.eval("read(across)"), "10,25,10,25,10,10,25,25");
    assert_eq!(tab.eval("read(down)"), "25,10,25,10,10,10,25,25");
}

#[test]
fn a_text_field_scrolls_to_its_caret_while_it_has_focus() {
    let mut tab = Tab::new("input{width:100px;font-size:10px}", "<input id=field><input id=other>");
    tab.eval("window.at = () => [field.scrollLeft > 0, field.scrollTop > 0].join(); field.value = 'long'.repeat(40); 0");
    assert_eq!(tab.eval("at()"), "false,false", "a value shows from its start");
    assert_eq!(tab.eval("field.focus(); field.setSelectionRange(160, 160); at()"), "true,false");
    assert_eq!(tab.eval("field.setSelectionRange(0, 0); at()"), "false,false", "the caret fits");
    assert_eq!(tab.eval("field.style = 'writing-mode:vertical-rl;width:auto;height:100px'; field.setSelectionRange(160, 160); at()"), "false,true");
    assert_eq!(tab.eval("other.focus(); at()"), "false,false");
}

#[test]
fn a_scroll_method_rejects_a_receiver_it_cannot_scroll() {
    let mut tab = Tab::new("", "<div id=box></div>");
    tab.eval("window.told = []; const tell = (name, call) => { try { call().then(() => told.push(name), e => told.push(name + e.name)); } catch (e) { told.push(name + ' thrown'); } };
        tell('element ', () => box.scrollTo.call({}, 0, 0)); tell('view ', () => box.scrollIntoView.call({})); tell('window ', () => scrollBy.call({}, 0, 0));
        tell('own', () => scrollTo(0, 0)); tell('self', () => self.scroll({ top: 0 })); 0");
    tab.rest();
    assert_eq!(tab.eval("told.sort().join()"), "element TypeError,own,self,view TypeError,window TypeError");
}

#[test]
fn the_pointer_passes_through_what_is_inert() {
    let mut tab = Tab::new(
        "#under,#over{position:absolute;left:0;top:0;width:100px;height:100px}#drawn{position:absolute;left:100px;top:0}",
        "<div id=under></div><div id=over inert>text<button>go</button></div>
         <svg id=drawn width=100 height=100><g id=group><rect id=rect width=100 height=100 /></g></svg>");
    tab.eval("window.told = []; onclick = e => told.push(e.target.id); 0");
    assert_eq!((tab.at(5, 5).as_str(), tab.top(150, 50).as_str()), ("under html", "rect"));
    tab.press(5.0, 5.0);
    assert_eq!(tab.eval("over.inert = false; group.style.interactivity = 'inert'; getComputedStyle(over).pointerEvents"), "auto");
    assert_eq!((tab.top(5, 5).as_str(), tab.top(150, 50).as_str()), ("over", "drawn"));
    tab.press(5.0, 5.0);
    assert_eq!(tab.eval("told.join()"), "under,over");
}

#[test]
fn documents_are_told_of_a_new_view() {
    let mut tab = Tab::new(
        "iframe{border:0;width:100px;height:80px}",
        "<iframe id=frame srcdoc='<p>'></iframe><div id=hidden style='display:none'><iframe id=late srcdoc='<p>'></iframe></div>");
    tab.eval("window.told = []; for (const f of [frame, late]) f.contentWindow.onresize = () => told.push([f.id, f.contentWindow.innerWidth].join(' '));
        frame.contentWindow.matchMedia('(min-width: 150px)').onchange = e => told.push('wide ' + e.matches);
        matchMedia('(prefers-color-scheme: dark)').onchange = e => told.push('dark ' + e.matches); 0");
    tab.idle();
    assert_eq!(tab.eval("told.join()"), "", "a document knows the view it was loaded in");
    tab.eval("frame.style.width = '200px'; 0");
    tab.idle();
    assert_eq!(tab.eval("told.splice(0).join()"), "frame 200,wide true");
    tab.eval("frame.style.opacity = '0.5'; hidden.style.display = ''; 0");
    tab.idle();
    assert_eq!(tab.eval("told.splice(0).join()"), "late 100");
    tab.eval("document.head.append(Object.assign(document.createElement('meta'), { name: 'color-scheme', content: 'dark' })); 0");
    tab.idle();
    assert_eq!(tab.eval("told.join()"), "dark true");
}

#[test]
fn an_image_button_tells_its_size() {
    let mut tab = Tab::new("#shown{width:40px;height:30px;border:2px solid}", "<input type=image id=shown><input type=image id=kept hidden width=7><input id=text width=7>");
    assert_eq!(tab.eval("[shown, kept, text].map(e => [e.width, e.height].join(' ')).join()"), "40 30,7 0,0 0");
    assert_eq!(tab.eval("kept.height = 9; [kept.height, kept.getAttribute('height')].join()"), "9,9");
}
