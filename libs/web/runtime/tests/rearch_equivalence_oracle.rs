//! Differential equivalence oracle for the browser rearchitecture (wave G0).
//!
//! Seeded mutation sequences drive a live document through its incremental style, layout, paint
//! and hit-test paths. After every step the live document must show exactly what a document
//! parsed, styled, laid out and painted from scratch for the same state shows. Both are compared
//! in canonical form: DOM nodes by tree path, resources and scroll ids by first use, so arena
//! slots and allocation order never decide a comparison. What only history decides (transitions,
//! animations, observer callbacks) replays the same inputs and turns in a second document that
//! restyles and lays out everything on every turn.
//!
//! Every scenario finishes by checking the live document against a full rebuild of its own DOM.
#![forbid(unsafe_code)]

mod rearch_oracle_common;

use makepad_web_types::{Point, Size, WebInputEvent};
use rearch_oracle_common::{same_lines, Canon, Doc};

/// Helpers every mutation script starts with.
const PRELUDE: &str = "var d=document,$=function(i){return d.getElementById(i)};\
function mk(t,id,c,x){var e=d.createElement(t);e.id=id;e.className=c;if(x)e.textContent=x;return e}\
function put(p,e,next){for(var i=0;i<next.length;i++){var n=$(next[i]);if(n&&n.parentNode===p)return p.insertBefore(e,n)}return p.appendChild(e)}\n";

/// Script-visible facts of every element in the composed tree: geometry, line fragments, computed
/// style, generated content, scroll ranges, slot distribution, then hit-testing on a grid with
/// shadow retargeting and the full hit stack.
const FACTS: &str = "(function(){\
var P=['display','position','color','background-color','opacity','transform','z-index','visibility','width','height',\
'margin-top','padding-top','outline-color','border-bottom-width','font-size','pointer-events','content-visibility','order'];\
var out=[];\
function nm(e){return e?(e.id?'#'+e.id:(e.localName||e.nodeName)):'null'}\
function row(e,k){var r=e.getBoundingClientRect(),cs=getComputedStyle(e),s=[k,nm(e),r.x,r.y,r.width,r.height];\
var cr=e.getClientRects();s.push(cr.length);if(cr.length>1)for(var i=0;i<cr.length;i++)s.push(cr[i].x,cr[i].y,cr[i].width,cr[i].height);\
for(var j=0;j<P.length;j++)s.push(cs.getPropertyValue(P[j]));\
['::before','::after'].forEach(function(ps){var p=getComputedStyle(e,ps);if(p.content!=='none'&&p.content!=='normal')s.push(ps,p.content,p.color,p.display,p.width)});\
if(e.scrollWidth>e.clientWidth||e.scrollHeight>e.clientHeight||e.scrollLeft||e.scrollTop)s.push('scroll',e.scrollLeft,e.scrollTop,e.scrollWidth,e.scrollHeight,e.clientWidth,e.clientHeight);\
if(e.assignedSlot)s.push('slot',nm(e.assignedSlot));\
if(e.localName==='slot')s.push('assigned',e.assignedNodes({flatten:true}).map(function(n){return n.nodeType===1?nm(n):JSON.stringify(n.data)}).join(','));\
out.push(s.join('|'))}\
function walk(root,k){var c=root.children;for(var i=0;i<c.length;i++){var e=c[i],ek=k+'/'+i;\
if(e.localName==='style'||e.localName==='script'||e.localName==='head')continue;row(e,ek);walk(e,ek);if(e.shadowRoot)walk(e.shadowRoot,ek+'/#shadow')}}\
walk(document.documentElement,'');\
out.push('scroll '+scrollX+','+scrollY+' active '+nm(document.activeElement));\
var W=innerWidth,H=innerHeight;\
for(var y=0;y<3;y++)for(var x=0;x<4;x++){var px=Math.floor((x+0.5)*W/4),py=Math.floor((y+0.5)*H/3),t=document.elementFromPoint(px,py),line='hit '+px+','+py+' '+nm(t);\
if(t&&t.shadowRoot)line+=' inner '+nm(t.shadowRoot.elementFromPoint(px,py));\
out.push(line+' stack '+document.elementsFromPoint(px,py).map(nm).join(','))}\
return out.join('\\n')})()";

/// Seeds of the mutation sequences; each scenario mixes its name in.
const SEEDS: [u64; 2] = [0x6a09_e667_f3bc_c908, 0xbb67_ae85_84ca_a73b];

#[test]
fn block_edits_retain_the_unchanged_ends_of_a_run() {
    let markup = "<!doctype html><style>body{margin:0;font:14px/19px sans-serif}
        main{display:flex;padding:7px;gap:12px} article{flex:1;min-width:0}
        header{height:42.375px} section{container-type:inline-size}
        aside{position:sticky;top:3px;align-self:flex-start;width:34px}
        .row{display:flex;margin:14px 0;gap:5px}.row b{flex:1;min-width:0}
        @container (max-width: 400px){.row b{color:navy}}</style>
        <main><article><header></header><section><div id=list><div class=row><b>Alpha</b><button>Go</button></div><div class=row><b>Two</b><button>Go</button></div><div class=row><b>Last</b><button>Go</button></div></div></section></article><aside>side</aside></main>";
    let mut live = Doc::load(markup, Size::new(330., 140.));
    let mut reference = Doc::load(markup, Size::new(330., 140.));
    let hits = [Point::new(40., 72.), Point::new(228., 116.), Point::new(305., 14.)];
    for doc in [&mut live, &mut reference] {
        doc.eval("var l=document.getElementById('list'); function add(i){let r=document.createElement('div');r.className='row';\
            r.innerHTML='<b>Wrapping text that will need another line</b><button>Go</button>';l.insertBefore(r,l.children[i]||null)}");
        doc.advance(16);
    }
    for (edit, kept) in [("add(0)", 3), ("l.children[0].remove()", 3), ("add(1)", 3),
        ("add(4)", 4), ("l.lastElementChild.remove()", 4), ("l.children[1].remove()", 3)]
    {
        let before = live.page.layout_work();
        for doc in [&mut live, &mut reference] { doc.eval(edit); doc.advance(16); }
        reference.rebuild();
        let after = live.page.layout_work();
        assert_eq!(live.canon(&hits).assert_same(&reference.canon(&hits), edit), 0);
        assert_eq!(live.eval(FACTS), reference.eval(FACTS), "{edit}");
        assert_eq!(after.retained_subtrees - before.retained_subtrees, kept, "{edit}: before={before:?}, after={after:?}");
        assert_eq!(after.copied, before.copied);
    }
}

#[test]
fn removing_rows_during_a_transition_cancels_their_effects_and_keeps_other_rows() {
    let markup = "<!doctype html><style>body{margin:0}section{display:flex;height:24px}
        .new{transition:opacity 1s}@starting-style{.new{opacity:0}}</style>
        <main id=list><section>first</section><section>last</section></main>";
    let mut doc = Doc::load(markup, Size::new(280., 160.));
    doc.eval("var l=document.getElementById('list'),canceled=0;function add(){l.insertAdjacentHTML('beforeend',\
        '<section class=new>changed</section><section class=new>again</section>');\
        l.lastChild.addEventListener('transitioncancel',()=>canceled++)}");
    for pass in 0..3 {
        doc.eval("add()");
        doc.advance(16);
        assert_eq!(doc.eval("document.getAnimations().length"), "2");
        let before = doc.page.layout_work();
        doc.eval("l.lastChild.remove();l.lastChild.remove()");
        doc.advance(16);
        let after = doc.page.layout_work();
        assert_eq!(doc.eval("document.getAnimations().length"), "0");
        assert_eq!(after.retained_subtrees - before.retained_subtrees, 2, "{pass} {before:?} {after:?}");
        assert_eq!(after.laid_out, before.laid_out);
        doc.advance(16);
        assert_eq!(doc.eval("canceled"), (pass + 1).to_string());
    }
    let hits = [Point::new(10., 35.), Point::new(10., 65.)];
    let actual = doc.canon(&hits);
    doc.rebuild();
    assert_eq!(actual.assert_same(&doc.canon(&hits), "removing transitioning rows"), 0);
}

#[test]
fn structural_edits_respect_other_changes_and_flow_dependencies() {
    let markup = "<!doctype html><style>body{margin:0;font:13px/18.35px sans-serif}
        main{padding:9.75px 5.125px;border:1px solid}
        .row{display:flex;margin:6.25px 3px 4.5px;gap:4px;padding:2px}
        .row b{flex:1;min-width:0}.row:nth-child(odd){background:#eee}
        .row[data-tag]::before{content:attr(data-tag)}
        </style><main id=l><div class=row id=r><b id=txt>One</b><button id=go>OK</button></div><div class=row><b>Two</b></div></main>";
    let view = Size::new(280., 90.);
    let (mut live, mut fresh) = (Doc::load(markup, view), Doc::load(markup, view));
    for doc in [&mut live, &mut fresh] {
        doc.eval(PRELUDE);
        doc.eval("function add(i){let row=mk('div','row'+i,'row');row.innerHTML='<b>New row number '+i+'</b>';\
            $('l').insertBefore(row,$('l').children[i]||null)}");
    }
    let points = grid(view);
    for step in [
        "add(0)",
        "$('go').textContent='New button label';add(1)",
        "$('r').dataset.tag='Number';$('go').disabled=true;add(2)",
        "$('r').removeAttribute('data-tag');$('txt').textContent='Changed';add(3)",
        "scrollTo(0,40);$('l').appendChild($('row0'))",
        "$('l').style.maxHeight='48px';$('l').style.overflow='auto';add(4)",
        "$('l').scrollTop=21;$('l').lastElementChild.remove()",
        "$('l').style.cssText='';document.body.appendChild(mk('div','foot','', 'After'));add(5)",
        "$('r').style.position='relative';$('go').style.position='absolute';add(6)",
    ] {
        for doc in [&mut live, &mut fresh] { doc.eval(step); doc.advance(16); }
        fresh.rebuild();
        assert_eq!(live.canon(&points).assert_same(&fresh.canon(&points), step), 0);
        assert_eq!(live.eval(FACTS), fresh.eval(FACTS), "{step}");
    }
}

#[test]
fn list_edits_preserve_static_positions_and_forced_geometry() {
    let markup = "<!doctype html><style>html{font-size:15px} body{margin:0;font:13px/18px sans-serif}
        .row{display:flex;margin:4px 0}.row b{flex:1;min-width:0}
        #pop{position:absolute;background:teal;height:28px;width:42px}
        </style><main id=l><div class=row><b>Before</b></div><div class=row><b>Last</b></div></main><div id=pop>Pop</div>";
    let view = Size::new(220., 150.);
    let (mut live, mut fresh) = (Doc::load(markup, view), Doc::load(markup, view));
    for doc in [&mut live, &mut fresh] {
        doc.eval(PRELUDE);
        doc.eval("function pushRow(t){let x=mk('div','','row');x.appendChild(mk('b','','',t));\
            $('l').appendChild(x);return x.getBoundingClientRect().height}");
    }
    let points = grid(view);
    for step in [
        "pushRow('A new long line that wraps into several lines of narrow text')",
        "$('l').lastElementChild.remove();$('pop').getBoundingClientRect().top",
        "$('pop').style.position='fixed';pushRow('New row')",
        "$('pop').remove();pushRow('After removal')",
        "pushRow('Long words: typographically different words');pushRow('Tail')",
        "$('l').lastElementChild.remove();$('l').getBoundingClientRect().height",
    ] {
        let observed = live.eval(step);
        assert_eq!(observed, fresh.eval(step), "{step}");
        for doc in [&mut live, &mut fresh] { doc.advance(16); }
        fresh.rebuild();
        assert_eq!(live.canon(&points).assert_same(&fresh.canon(&points), step), 0);
        assert_eq!(live.eval(FACTS), fresh.eval(FACTS), "{step}");
    }
}

/// SplitMix64: a fixed, platform-independent sequence per seed.
struct Rng(u64);

impl Rng {
    fn new(seed: u64, name: &str) -> Self {
        Self(name.bytes().fold(seed, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3)))
    }

    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) % n as u64) as usize
    }
}

fn grid(view: Size) -> Vec<Point> {
    (0..6).flat_map(|y| (0..8).map(move |x| Point::new(((x as f32 + 0.5) * view.width / 8.).floor(),
        ((y as f32 + 0.5) * view.height / 6.).floor()))).collect()
}

/// The canonical render state of a document and its script-visible facts.
struct Snapshot {
    canon: Canon,
    facts: Vec<String>,
}

impl Snapshot {
    fn of(doc: &mut Doc, view: Size, extra: &str) -> Self {
        let mut facts: Vec<String> = doc.eval(FACTS).lines().map(str::to_owned).collect();
        if !extra.is_empty() { facts.extend(doc.eval(extra).lines().map(str::to_owned)); }
        Self { canon: doc.canon(&grid(view)), facts }
    }

    /// Returns the lines that matched only at 1/64 px.
    fn assert_same(&self, reference: &Snapshot, label: &str) -> usize {
        self.canon.assert_same(&reference.canon, label)
            + same_lines(&self.facts, &reference.facts, label, "script-visible geometry, style and hit facts")
    }
}

/// Two rendering updates: one to notice what changed (content relevance, observers), one to show it.
fn settle(doc: &mut Doc) {
    doc.advance(0);
    doc.advance(0);
}

fn on(v: u8, class: &'static str) -> &'static str {
    if v == 1 { class } else { "" }
}

/// Grows a run of numbered elements from `old` to `new` with `insert` (`#` stands for the number),
/// or shrinks it from the highest number down.
fn resize_run(prefix: &str, old: u8, new: u8, insert: &str) -> String {
    if new > old {
        (old..new).map(|i| insert.replace('#', &i.to_string())).collect::<Vec<_>>().join(";")
    } else {
        (new..old).rev().map(|i| format!("$('{prefix}{i}').remove()")).collect::<Vec<_>>().join(";")
    }
}

/// A document whose state is a vector of knobs. `html` builds the document of a state from scratch;
/// `script` moves a live document from `old` to the state's value of knob `k`; `after` runs on every
/// document once loaded (scroll offsets, focus). With `pointer` spots the last knob is the mouse.
struct Scenario {
    name: &'static str,
    view: Size,
    knobs: &'static [u8],
    pointer: &'static [(f32, f32)],
    html: fn(&[u8]) -> String,
    script: fn(usize, u8, &[u8]) -> String,
    after: fn(&[u8]) -> String,
}

impl Scenario {
    fn open(&self, state: &[u8]) -> Doc {
        let mut doc = Doc::load(&(self.html)(state), self.view);
        let after = (self.after)(state);
        if !after.is_empty() { doc.eval(&format!("{PRELUDE}{after}")); }
        if let Some(&(x, y)) = self.pointer.get(state.get(self.knobs.len()).copied().unwrap_or(0) as usize) {
            doc.input(WebInputEvent::MouseMove { x, y });
        }
        settle(&mut doc);
        doc
    }

    fn run(&self, steps: usize) {
        let mut counts = self.knobs.to_vec();
        if !self.pointer.is_empty() { counts.push(self.pointer.len() as u8); }
        let mut drift = 0;
        for seed in SEEDS {
            let mut rng = Rng::new(seed, self.name);
            let mut state = vec![0u8; counts.len()];
            let mut live = self.open(&state);
            for step in 0..steps {
                let k = rng.below(counts.len());
                let old = state[k];
                state[k] = ((old as usize + 1 + rng.below(counts[k] as usize - 1)) % counts[k] as usize) as u8;
                let label = format!("{} seed {seed:#x} step {step}: knob {k} {old} -> {} in {state:?}", self.name, state[k]);
                if k == self.knobs.len() {
                    let (x, y) = self.pointer[state[k] as usize];
                    live.input(WebInputEvent::MouseMove { x, y });
                } else {
                    // Half the steps read layout inside the mutating task (a forced synchronous
                    // layout), half leave it to the next frame.
                    let read = if rng.below(2) == 0 { ";d.body.getBoundingClientRect().height" } else { "" };
                    live.eval(&format!("{PRELUDE}{}{read}", (self.script)(k, old, &state)));
                    if let Some(&(x, y)) = self.pointer.get(state.get(self.knobs.len()).copied().unwrap_or(0) as usize) {
                        // The pointer stays put; the platform repeats its position after layout.
                        live.input(WebInputEvent::MouseMove { x, y });
                    }
                }
                settle(&mut live);
                let mut fresh = self.open(&state);
                drift += Snapshot::of(&mut live, self.view, "").assert_same(&Snapshot::of(&mut fresh, self.view, ""), &label);
            }
            let before = Snapshot::of(&mut live, self.view, "");
            live.rebuild();
            settle(&mut live);
            drift += before.assert_same(&Snapshot::of(&mut live, self.view, ""),
                &format!("{} seed {seed:#x}: live document against a full rebuild of its own DOM", self.name));
        }
        assert_eq!(drift, 0, "{}: seeded steps", self.name);
        eprintln!("ORACLE {}: {} seeded steps equal at 1/64 px; {drift} lines differ below it", self.name, steps * SEEDS.len());
    }
}

// ---------------------------------------------------------------------------------------------
// DOM and style: pseudo-elements, :nth-child(of S), :nth-last-child(of S), :has(), @scope,
// attr() generated content, front, middle and end insertions.

const STYLE_CSS: &str = "body{margin:0;font:14px/18px sans-serif}\
.list{display:flex;flex-wrap:wrap;gap:4px;width:380px}\
.item{width:56px;height:20px;background:rgb(221,221,221)}.item:nth-child(5n){width:70px}\
.item.k{background:rgb(200,220,255)}\
.item:nth-child(2n of .k){outline:2px solid rgb(0,90,200)}\
.item:nth-last-child(1 of .k){border-bottom:3px solid rgb(200,0,0)}\
.item.k::before{content:attr(data-n);color:rgb(0,0,140)}\
.item.hot::after{content:'*';color:rgb(220,120,0)}\
.card{padding:4px;margin:4px 0;border:1px solid rgb(150,150,150)}\
.card:has(.badge.live){background:rgb(255,240,200)}\
.card:has(+ .card.sel){border-color:rgb(0,160,0)}.card.sel{border-width:3px}\
@scope (.scope) to (.limit) {p{color:rgb(150,0,150);font-weight:bold}}";

fn item(out: &mut String, id: &str, class: &str, extra: &str) {
    out.push_str(&format!("<div class=\"{class}\" id={id}{extra}>{id}</div>"));
}

fn style_html(s: &[u8]) -> String {
    let mut items = String::new();
    for i in (0..s[7]).rev() { item(&mut items, &format!("f{i}"), "item", ""); }
    for i in 0..8 {
        if i == 4 { for m in 0..s[8] { item(&mut items, &format!("m{m}"), "item", ""); } }
        let k = if i < 6 { on(s[i], " k") } else { "" };
        let hot = if i == 3 { on(s[6], " hot") } else { "" };
        let n = if i == 0 { ["0", "10", "200"][s[14] as usize].to_owned() } else { i.to_string() };
        item(&mut items, &format!("b{i}"), &format!("item{k}{hot}"), &format!(" data-n={n}"));
    }
    for e in 0..s[9] { item(&mut items, &format!("e{e}"), "item", ""); }
    format!("<!doctype html><style>{STYLE_CSS}</style><div class=list id=list>{items}</div>\
        <div class=card id=c0><span class=\"badge{}\" id=bd>badge</span></div><div class=\"card{}\" id=c1>card one</div>\
        <div class=\"{}\" id=sc><p id=p0>in scope</p><div class=\"{}\" id=lim><p id=p1>past the limit</p></div></div>",
        on(s[10], " live"), on(s[11], " sel"), on(s[12], "scope"), on(s[13], "limit"))
}

fn style_script(k: usize, old: u8, s: &[u8]) -> String {
    let on = s[k] == 1;
    match k {
        0..=5 => format!("$('b{k}').classList.toggle('k',{on})"),
        6 => format!("$('b3').classList.toggle('hot',{on})"),
        7 => resize_run("f", old, s[k], "var l=$('list');l.insertBefore(mk('div','f#','item','f#'),l.firstChild)"),
        8 => resize_run("m", old, s[k], "put($('list'),mk('div','m#','item','m#'),['b4'])"),
        9 => resize_run("e", old, s[k], "$('list').appendChild(mk('div','e#','item','e#'))"),
        10 => format!("$('bd').classList.toggle('live',{on})"),
        11 => format!("$('c1').classList.toggle('sel',{on})"),
        12 => format!("$('sc').classList.toggle('scope',{on})"),
        13 => format!("$('lim').classList.toggle('limit',{on})"),
        _ => format!("$('b0').setAttribute('data-n','{}')", ["0", "10", "200"][s[k] as usize]),
    }
}

// ---------------------------------------------------------------------------------------------
// Shadow DOM: slot distribution, ::slotted, :host, :host(), ::part, :has-slotted, renamed slots,
// imperatively attached shadow roots next to declarative ones.

const SHADOW_CSS: &str = "body{margin:0;font:14px/18px sans-serif}x-card{display:block;margin:4px;width:300px}\
x-card.wide{width:360px}x-card::part(title){color:rgb(0,0,200)}\
x-card.alt::part(title){color:rgb(200,0,0);text-decoration:underline}.out{color:rgb(0,100,0)}";

const SHADOW_INNER_CSS: &str = ":host{display:block;border:2px solid rgb(100,100,100);padding:4px}\
:host(.alt){border-color:rgb(200,0,0)}slot{display:block;min-height:4px}\
slot[name=title]:has-slotted{background:rgb(230,255,230)}#sd:has-slotted{outline:1px solid rgb(0,150,0)}\
::slotted(.urgent){color:rgb(200,0,0);font-weight:bold}::slotted(p){margin:2px 0}h3{margin:0;font-size:16px}";

fn shadow_tree(title: &str) -> String {
    format!("<style>{SHADOW_INNER_CSS}</style><h3 part=title id=t><slot name={title} id=st>Untitled</slot></h3>\
        <div id=bod><slot id=sd>empty</slot></div><footer part=foot id=f><slot name=foot id=sf></slot></footer>")
}

fn shadow_html(s: &[u8]) -> String {
    let lt = match s[0] { 1 => "<span id=lt class=\"\" slot=title>Title</span>", 2 => "<span id=lt class=\"\" slot=foot>Title</span>", _ => "" };
    let lp1 = if s[2] == 1 { "<p id=lp1 class=\"\">second</p>" } else { "" };
    let h1 = if s[7] == 1 {
        format!("<x-card id=h1 class=\"\"><template shadowrootmode=open>{}</template><b id=h1b class=\"urgent\">x</b></x-card>", shadow_tree("title"))
    } else { String::new() };
    format!("<!doctype html><style>{SHADOW_CSS}</style><x-card id=h0 class=\"{}{}\"><template shadowrootmode=open>{}</template>\
        {lt}<p id=lp0 class=\"{}\">para</p>{lp1}<i id=li{}>loose</i></x-card>{h1}<p id=tail class=out>tail</p>",
        on(s[4], " wide"), on(s[5], " alt"), shadow_tree(if s[6] == 1 { "heading" } else { "title" }), on(s[1], "urgent"),
        on(s[3], " slot=foot"))
}

fn shadow_script(k: usize, old: u8, s: &[u8]) -> String {
    let on = s[k] == 1;
    let slot = |v: u8| if v == 1 { "title" } else { "foot" };
    match k {
        0 => match (old, s[k]) {
            (0, v) => format!("var e=mk('span','lt','','Title');e.setAttribute('slot','{}');var h=$('h0');h.insertBefore(e,h.firstChild)", slot(v)),
            (_, 0) => "$('lt').remove()".into(),
            (_, v) => format!("$('lt').setAttribute('slot','{}')", slot(v)),
        },
        1 => format!("$('lp0').classList.toggle('urgent',{on})"),
        2 => if on { "put($('h0'),mk('p','lp1','','second'),['li'])".into() } else { "$('lp1').remove()".into() },
        3 => if on { "$('li').setAttribute('slot','foot')".into() } else { "$('li').removeAttribute('slot')".into() },
        4 => format!("$('h0').classList.toggle('wide',{on})"),
        5 => format!("$('h0').classList.toggle('alt',{on})"),
        6 => format!("$('h0').shadowRoot.getElementById('st').name='{}'", if on { "heading" } else { "title" }),
        _ => if on {
            format!("var h=mk('x-card','h1','',null);h.attachShadow({{mode:'open'}}).innerHTML='{}';\
                h.appendChild(mk('b','h1b','urgent','x'));put(d.body,h,['tail'])", shadow_tree("title"))
        } else { "$('h1').remove()".into() },
    }
}

// ---------------------------------------------------------------------------------------------
// Container queries (nested named size queries, a style query), @starting-style on an inserted
// element and under an ancestor revealed from display:none, content-visibility:auto sections
// that become relevant as the viewport scrolls.

const CONTAINER_CSS: &str = "html{overflow-anchor:none}body{margin:0;font:14px/18px sans-serif}\
.outer{container:outer / inline-size;width:200px}.outer.w{width:420px}.inner{container:inner / inline-size}\
.theme{container-name:theme;--tone:light}.theme.dark{--tone:dark}\
.leaf{height:20px;background:rgb(200,200,200)}\
@container outer (min-width: 300px){.leaf{background:rgb(0,120,200)}@container inner (min-width: 150px){.leaf{height:36px;color:rgb(255,255,255)}}}\
@container theme style(--tone: dark){.leaf{border:2px solid rgb(255,200,0)}}\
.panel{display:none}.panel.open{display:block}\
.pop{transition:opacity 400ms linear,translate 400ms linear;opacity:1;translate:0 0;height:24px;background:rgb(60,160,90)}\
@starting-style{.pop{opacity:0;translate:0 12px}}\
.spacer{height:600px}\
.cv{content-visibility:auto;contain-intrinsic-size:300px 120px;border:1px solid rgb(0,0,0)}.cv.tall{contain-intrinsic-size:300px 260px}";

const CV_TEXT: [&str; 3] = ["short", "a longer paragraph of words that wraps across several lines in the section", "x"];
const CONTAINER_SCROLL: [u32; 3] = [0, 200, 420];

fn container_html(s: &[u8]) -> String {
    let pop2 = if s[4] == 1 { "<div id=pop2 class=\"pop\">inserted</div>" } else { "" };
    let cv = |i: usize, text: &str, tall: bool| format!("<section class=\"cv{}\" id=cv{i}><p id=cvp{i}><span id=cvt{i}>{text}</span></p><p>more</p></section>",
        if tall { " tall" } else { "" });
    format!("<!doctype html><style>{CONTAINER_CSS}</style><div class=\"theme{}\" id=th><div class=\"outer{}\" id=o>\
        <div class=inner id=in style=\"width: {};\"><div class=leaf id=leaf>leaf</div></div></div></div>\
        <div class=\"panel{}\" id=panel><div class=pop id=pop1>revealed</div></div>{pop2}<div class=spacer id=spacer></div>{}{}",
        on(s[0], " dark"), on(s[1], " w"), ["50%", "80%"][s[2] as usize], on(s[3], " open"),
        cv(0, CV_TEXT[s[5] as usize], false), cv(1, "second section", s[7] == 1))
}

fn container_script(k: usize, _old: u8, s: &[u8]) -> String {
    let on = s[k] == 1;
    match k {
        0 => format!("$('th').classList.toggle('dark',{on})"),
        1 => format!("$('o').classList.toggle('w',{on})"),
        2 => format!("$('in').style.setProperty('width','{}')", ["50%", "80%"][s[k] as usize]),
        3 => format!("$('panel').classList.toggle('open',{on})"),
        4 => if on { "put(d.body,mk('div','pop2','pop','inserted'),['spacer'])".into() } else { "$('pop2').remove()".into() },
        5 => format!("$('cvt0').firstChild.data='{}'", CV_TEXT[s[k] as usize]),
        6 => container_after(s),
        _ => format!("$('cv1').classList.toggle('tall',{on})"),
    }
}

fn container_after(s: &[u8]) -> String {
    format!("scrollTo(0,{})", CONTAINER_SCROLL[s[6] as usize])
}

// ---------------------------------------------------------------------------------------------
// Layout: block rectangles, line breaks, intrinsic sizes, margin collapsing (through parents and
// empty blocks), floats and clearance, inline-block and flex baselines.

const FLOW_CSS: &str = "body{margin:0;font:16px/20px sans-serif}\
.mc{margin:12px 0;background:rgb(240,240,240)}.mc.pad{padding-top:1px}\
.empty{margin:8px 0}.empty.filled{min-height:1px}\
.fl{float:left;width:60px;height:50px;background:rgb(200,100,100);margin-right:6px}.fl.big{height:90px}\
.fr{float:right;width:40px;height:30px;background:rgb(100,100,200)}.gone{display:none}\
.ib{display:inline-block;vertical-align:baseline;padding:2px;border:1px solid rgb(50,50,50)}.ib.tall{font-size:28px;line-height:32px}\
.clr{clear:both}.fc{display:inline-block;width:fit-content;max-width:100%;background:rgb(230,250,230)}\
.mx{width:max-content;background:rgb(250,230,230)}.mn{width:min-content;background:rgb(230,230,250)}\
.fb{display:flex;align-items:baseline;gap:6px}.fb.end{align-items:flex-end}.fb .a{font-size:24px;line-height:30px}\
#p1.lh{line-height:28px}";

const FLOW_TEXT: [&str; 3] = ["Short text.", "Words that wrap around the floats and keep going across several lines of the column",
    "Another sentence, of medium length, that wraps."];
const FLOW_FIT: [&str; 2] = ["fit", "fit content that is longer than the column is wide so it wraps"];
const FLOW_WIDTH: [u32; 3] = [260, 200, 320];

fn flow_html(s: &[u8]) -> String {
    format!("<!doctype html><style>{FLOW_CSS}</style><div id=col style=\"width: {}px;\">\
        <div class=\"mc{}\" id=m1><div class=mc id=m2>collapse</div></div><div class=\"empty{}\" id=em></div>\
        <p id=p1 class=\"{}\"><span class=\"fl{}\" id=fl></span><span class=\"fr{}\" id=fr></span><span id=t1>{}</span> \
        <span class=\"ib{}\" id=ib>ib</span> tail</p><div class=\"{}\" id=clr>cleared</div>\
        <div class=fc id=fc><span id=fct>{}</span></div><div class=mx id=mx>max content text</div>\
        <div class=mn id=mn>min content text</div><div class=\"fb{}\" id=fb><span class=a id=fa>Big</span><span id=fs>small</span>\
        <div class=ib id=fbi>box</div></div></div>",
        FLOW_WIDTH[s[0] as usize], on(s[1], " pad"), on(s[2], " filled"), on(s[10], "lh"), on(s[3], " big"), on(s[7], " gone"),
        FLOW_TEXT[s[5] as usize], on(s[4], " tall"), on(s[8], "clr"), FLOW_FIT[s[6] as usize], on(s[9], " end"))
}

fn flow_script(k: usize, _old: u8, s: &[u8]) -> String {
    let on = s[k] == 1;
    let toggle = |id: &str, class: &str| format!("$('{id}').classList.toggle('{class}',{on})");
    match k {
        0 => format!("$('col').style.setProperty('width','{}px')", FLOW_WIDTH[s[k] as usize]),
        1 => toggle("m1", "pad"),
        2 => toggle("em", "filled"),
        3 => toggle("fl", "big"),
        4 => toggle("ib", "tall"),
        5 => format!("$('t1').firstChild.data='{}'", FLOW_TEXT[s[k] as usize]),
        6 => format!("$('fct').firstChild.data='{}'", FLOW_FIT[s[k] as usize]),
        7 => toggle("fr", "gone"),
        8 => toggle("clr", "clr"),
        9 => toggle("fb", "end"),
        _ => toggle("p1", "lh"),
    }
}

// ---------------------------------------------------------------------------------------------
// Layout: front, middle and end insertions and removals in a long list scrolled anywhere, flex
// `order` with a reversed main axis, grid placement with spans, dense packing and `order`.

const LIST_CSS: &str = "html{overflow-anchor:none}body{margin:0;font:14px/18px sans-serif}\
.long{width:300px}.row{padding:2px 4px;border-bottom:1px solid rgb(220,220,220)}.row.big{font-size:20px;line-height:24px}\
.flex{display:flex;gap:4px;width:300px;margin:6px 0}.flex.rev{flex-direction:row-reverse}\
.fi{width:40px;height:20px;background:rgb(180,200,220)}\
.grid{display:grid;grid-template-columns:repeat(3,60px);grid-auto-flow:row dense;gap:2px;width:200px}\
.gi{height:20px;background:rgb(220,200,180)}.gi.span{grid-column:span 2}";

const ROW_TEXT: &str = "lorem ipsum dolor sit amet, text that wraps in the list";
const ORDERS: [&str; 3] = ["0", "-1", "5"];
const LIST_SCROLL: [u32; 3] = [0, 300, 700];

fn list_html(s: &[u8]) -> String {
    let mut rows = String::new();
    let mut row = |id: String, class: &str, text: &str| rows.push_str(&format!("<div class=\"{class}\" id={id}>{id} {text}</div>"));
    for i in (0..s[0]).rev() { row(format!("lf{i}"), "row", ROW_TEXT); }
    for i in 0..30 {
        if i == 15 { for m in 0..s[1] { row(format!("lm{m}"), "row", ROW_TEXT); } }
        if i == 5 && s[11] == 1 { continue; }
        let text = if i == 0 && s[4] == 1 { "changed" } else { ROW_TEXT };
        row(format!("r{i}"), if i == 20 && s[3] == 1 { "row big" } else { "row" }, text);
    }
    for i in 0..s[2] { row(format!("le{i}"), "row", ROW_TEXT); }
    let flex: String = (0..5).map(|i| match i {
        1 | 3 => format!("<div class=fi id=fi{i} style=\"order: {};\">{i}</div>", ORDERS[s[if i == 1 { 6 } else { 7 }] as usize]),
        _ => format!("<div class=fi id=fi{i}>{i}</div>"),
    }).collect();
    let grid: String = (0..6).map(|i| match i {
        0 | 2 => format!("<div class=\"gi{}\" id=gi{i}>{i}</div>", on(s[if i == 0 { 8 } else { 9 }], " span")),
        4 => format!("<div class=gi id=gi4 style=\"order: {};\">4</div>", ORDERS[s[10] as usize]),
        _ => format!("<div class=gi id=gi{i}>{i}</div>"),
    }).collect();
    format!("<!doctype html><style>{LIST_CSS}</style><div class=long id=long>{rows}</div>\
        <div class=\"flex{}\" id=fx>{flex}</div><div class=grid id=gr>{grid}</div>", on(s[5], " rev"))
}

fn list_script(k: usize, old: u8, s: &[u8]) -> String {
    let on = s[k] == 1;
    let row = |id: &str| format!("mk('div','{id}','row','{id} {ROW_TEXT}')");
    match k {
        0 => resize_run("lf", old, s[k], &format!("var l=$('long');l.insertBefore({},l.firstChild)", row("lf#"))),
        1 => resize_run("lm", old, s[k], &format!("put($('long'),{},['r15'])", row("lm#"))),
        2 => resize_run("le", old, s[k], &format!("$('long').appendChild({})", row("le#"))),
        3 => format!("$('r20').classList.toggle('big',{on})"),
        4 => format!("$('r0').firstChild.data='r0 {}'", if on { "changed" } else { ROW_TEXT }),
        5 => format!("$('fx').classList.toggle('rev',{on})"),
        6 | 7 => format!("$('fi{}').style.setProperty('order','{}')", if k == 6 { 1 } else { 3 }, ORDERS[s[k] as usize]),
        8 | 9 => format!("$('gi{}').classList.toggle('span',{on})", if k == 8 { 0 } else { 2 }),
        10 => format!("$('gi4').style.setProperty('order','{}')", ORDERS[s[k] as usize]),
        11 => if on { "$('r5').remove()".into() } else { format!("put($('long'),{},['r6'])", row("r5")) },
        _ => list_after(s),
    }
}

fn list_after(s: &[u8]) -> String {
    format!("scrollTo(0,{})", LIST_SCROLL[s[12] as usize])
}

// ---------------------------------------------------------------------------------------------
// Layout: an anchor-positioned overlay, an auto-inset (static position) overlay, and the negative
// scroll ranges of right-to-left and reversed flex scrollers.

const OVERLAY_CSS: &str = "body{margin:0;font:14px/18px sans-serif}#wrap{position:relative;padding:4px}\
#anc{anchor-name:--a;width:60px;height:20px;background:rgb(200,200,200)}\
.tip{position:absolute;position-anchor:--a;top:anchor(bottom);left:anchor(left);width:90px;height:24px;background:rgb(30,30,30);display:none}\
.tip.open{display:block}.auto{position:absolute;width:50px;height:16px;background:rgb(0,150,0)}.gone{display:none}\
.rtl{direction:rtl;overflow:auto;width:150px;height:50px;white-space:nowrap;margin:6px 0}\
.rev{display:flex;flex-direction:row-reverse;overflow:auto;width:150px;height:50px;margin:6px 0}\
.colrev{display:flex;flex-direction:column-reverse;overflow:auto;width:150px;height:60px;margin:6px 0}\
.it{display:inline-block;width:40px;height:30px;background:rgb(100,150,200);flex:none;margin:2px}";

const ANCHOR_X: [u32; 3] = [0, 40, 90];
const RTL_COUNT: [u8; 2] = [4, 7];
const RTL_SCROLL: [i32; 3] = [0, -30, -70];
const REV_COUNT: [u8; 2] = [5, 8];

fn overlay_html(s: &[u8]) -> String {
    let items = |tag: &str, prefix: &str, n: u8| -> String {
        (0..n).map(|i| format!("<{tag} class=\"it\" id={prefix}{i}>{i}</{tag}>")).collect()
    };
    format!("<!doctype html><style>{OVERLAY_CSS}</style><div id=wrap><div id=anc style=\"margin-left: {}px;\"></div>\
        <div class=\"tip{}\" id=tip></div><p id=ap><span id=apt>{}</span><span class=\"auto{}\" id=auto></span> after</p></div>\
        <div class=rtl id=rtl>{}</div><div class=rev id=rev>{}</div><div class=colrev id=colrev>{}</div>",
        ANCHOR_X[s[0] as usize], on(s[1], " open"), if s[3] == 1 { "a longer run of text before" } else { "before" },
        on(s[2], " gone"), items("span", "rt", RTL_COUNT[s[4] as usize]), items("div", "rv", REV_COUNT[s[8] as usize]),
        items("div", "cr", 5))
}

fn overlay_script(k: usize, _old: u8, s: &[u8]) -> String {
    let on = s[k] == 1;
    // A scroller keeps its clamped offset when its content grows back; set the knob's again.
    let count = |id: &str, tag: &str, prefix: &str, n: u8| format!("var r=$('{id}');\
        for(var i=r.children.length;i<{n};i++)r.appendChild(mk('{tag}','{prefix}'+i,'it',''+i));\
        while(r.children.length>{n})r.lastChild.remove();{}", overlay_after(s));
    match k {
        0 => format!("$('anc').style.setProperty('margin-left','{}px')", ANCHOR_X[s[k] as usize]),
        1 => format!("$('tip').classList.toggle('open',{on})"),
        2 => format!("$('auto').classList.toggle('gone',{on})"),
        3 => format!("$('apt').firstChild.data='{}'", if on { "a longer run of text before" } else { "before" }),
        4 => count("rtl", "span", "rt", RTL_COUNT[s[k] as usize]),
        8 => count("rev", "div", "rv", REV_COUNT[s[k] as usize]),
        _ => overlay_after(s),
    }
}

fn overlay_after(s: &[u8]) -> String {
    format!("$('rtl').scrollLeft={};$('rev').scrollLeft={};$('colrev').scrollTop={}",
        RTL_SCROLL[s[5] as usize], [0, -50][s[6] as usize], [0, -40][s[7] as usize])
}

// ---------------------------------------------------------------------------------------------
// Paint and stacking: Appendix E order with negative and positive z-index descendants of a
// non-stacking parent, position:fixed contained by transform and filter, nested sticky in a
// scroller, a 3D scene with hidden back faces, backdrop-filter, SVG <use> of a symbol and a
// referenced SVG filter.

const PAINT_CSS: &str = "html{overflow-anchor:none}body{margin:0;height:900px;font:14px/18px sans-serif}\
.a{position:relative;width:220px;height:70px;background:rgb(220,220,220);margin:10px}.a.ctx{opacity:0.9}\
.n{position:absolute;left:10px;top:10px;width:80px;height:40px;background:rgb(200,0,0)}\
.p{position:absolute;left:50px;top:25px;width:80px;height:40px;background:rgb(0,0,200)}\
.sib{position:relative;margin:-50px 0 0 120px;width:120px;height:50px;background:rgb(0,160,0);z-index:1}.sib.up{z-index:3}\
.box{margin:10px;width:150px;height:60px;border:1px solid rgb(0,0,0)}.box.tf{transform:translateX(5px)}.box.flt{filter:brightness(0.9)}\
.fx{position:fixed;top:6px;right:6px;width:30px;height:30px;background:rgb(250,150,0)}\
.sc{overflow:auto;height:100px;width:200px;margin:10px}\
.st1{position:sticky;top:0;background:rgb(240,240,180);height:20px}.st2{position:sticky;top:20px;background:rgb(180,240,240);height:20px}\
.blk{height:60px}.scene{position:relative;perspective:300px;width:240px;height:60px;margin:10px}\
.cube{transform-style:preserve-3d;transform:rotateY(0deg);width:60px;height:40px}\
.cube.r1{transform:rotateY(35deg)}.cube.r2{transform:rotateY(160deg)}\
.face{position:absolute;width:60px;height:40px;background:rgb(120,0,160);backface-visibility:hidden}\
.face.b{transform:rotateY(180deg) translateZ(1px);background:rgb(0,120,60)}\
.bd{position:absolute;left:150px;top:5px;width:80px;height:50px;background:rgba(255,255,255,0.3)}.bd.on{backdrop-filter:blur(3px)}";

const N_Z: [&str; 2] = ["-1", "3"];
const P_Z: [&str; 3] = ["2", "-2", "0"];
const SVG_FILL: [&str; 2] = ["rgb(200,0,0)", "rgb(0,0,200)"];

fn paint_html(s: &[u8]) -> String {
    format!("<!doctype html><style>{PAINT_CSS}</style><div class=\"a{}\" id=a><div class=n id=n style=\"z-index: {};\"></div>\
        <div class=p id=p style=\"z-index: {};\"></div></div><div class=\"sib{}\" id=sib></div>\
        <div class=\"box{}{}\" id=box><div class=fx id=fx></div>fixed host</div>\
        <div class=sc id=sc><div class=st1 id=st1>outer sticky</div><div class=blk></div><section id=sec><div class=st2 id=st2>inner</div>\
        <div class=blk></div><div class=blk></div></section><div class=blk></div></div>\
        <div class=scene id=scene><div class=\"cube{}\" id=cube><div class=face id=ff>F</div><div class=\"face b\" id=fb>B</div></div>\
        <div class=\"bd{}\" id=bd></div></div>\
        <svg width=120 height=60 id=svg><defs><filter id=f><feGaussianBlur id=fg stdDeviation=\"{}\"></feGaussianBlur></filter>\
        <symbol id=sym viewBox=\"0 0 20 20\"><rect id=sr width=20 height=20 fill=\"{}\"></rect></symbol></defs>\
        <use href=\"#sym\" x=0 y=0 width=40 height=40 filter=\"url(#f)\"></use><use href=\"#sym\" x=60 y=10 width=30 height=30></use></svg>",
        on(s[0], " ctx"), N_Z[s[1] as usize], P_Z[s[2] as usize], on(s[11], " up"), on(s[3], " tf"), on(s[4], " flt"),
        ["", " r1", " r2"][s[7] as usize], on(s[8], " on"), ["0", "2"][s[10] as usize], SVG_FILL[s[9] as usize])
}

fn paint_script(k: usize, _old: u8, s: &[u8]) -> String {
    let on = s[k] == 1;
    let toggle = |id: &str, class: &str| format!("$('{id}').classList.toggle('{class}',{on})");
    match k {
        0 => toggle("a", "ctx"),
        1 => format!("$('n').style.setProperty('z-index','{}')", N_Z[s[k] as usize]),
        2 => format!("$('p').style.setProperty('z-index','{}')", P_Z[s[k] as usize]),
        3 => toggle("box", "tf"),
        4 => toggle("box", "flt"),
        5 | 6 => paint_after(s),
        7 => format!("var c=$('cube');c.classList.remove('r1','r2');{}", ["", "c.classList.add('r1')", "c.classList.add('r2')"][s[k] as usize]),
        8 => toggle("bd", "on"),
        9 => format!("$('sr').setAttribute('fill','{}')", SVG_FILL[s[k] as usize]),
        10 => format!("$('fg').setAttribute('stdDeviation','{}')", ["0", "2"][s[k] as usize]),
        _ => toggle("sib", "up"),
    }
}

fn paint_after(s: &[u8]) -> String {
    format!("scrollTo(0,{});$('sc').scrollTop={}", [0, 60][s[5] as usize], [0, 30, 90][s[6] as usize])
}

// ---------------------------------------------------------------------------------------------
// Hit-testing: overlapping boxes with pointer-events and z-index changes, shadow retargeting,
// :hover that changes layout (also inside a shadow tree), :focus-within that changes layout.

const HIT_CSS: &str = "html{overflow-anchor:none}body{margin:0;font:14px/18px sans-serif}\
.stack{position:relative;width:240px;height:120px;margin:8px}\
.under{position:absolute;left:0;top:0;width:200px;height:100px;background:rgb(200,220,240)}\
.over{position:absolute;left:40px;top:20px;width:120px;height:60px;background:rgba(255,0,0,0.4);z-index:1}\
.over.ghost{pointer-events:none}.over.low{z-index:-1}\
.btn{display:inline-block;padding:4px 8px;margin:4px;background:rgb(230,230,230)}.btn:hover{background:rgb(0,120,255);padding:6px 10px}\
.fw{padding:4px;margin:8px;border:2px solid rgb(180,180,180)}.fw:focus-within{border-color:rgb(0,150,0);padding:8px}\
x-tile{display:block;width:150px;height:40px;margin:8px}";

const HIT_SHADOW_CSS: &str = ":host{display:block;background:rgb(240,240,200)}\
#inner{margin:4px;height:24px;background:rgb(0,0,0)}#inner:hover{background:rgb(255,0,255);margin-left:12px}";

const HIT_SPOTS: [(f32, f32); 6] = [(300., 380.), (60., 40.), (20., 100.), (80., 140.), (30., 262.), (40., 318.)];
const TILE_WIDTH: [u32; 2] = [60, 120];

fn hit_html(s: &[u8]) -> String {
    format!("<!doctype html><style>{HIT_CSS}</style><div class=stack id=stack style=\"margin-left: {}px;\">\
        <div class=under id=under><span id=ut>under text</span></div><div class=\"over{}{}\" id=over><i id=oi>over</i></div></div>\
        <div id=bar><span class=btn id=b1>One</span><span class=btn id=b2>{}</span><span class=btn id=b3>Three</span></div>\
        <div class=fw id=fw1><input id=in1 value=a></div><div class=fw id=fw2><input id=in2 value=b><button id=bt>go</button></div>\
        <x-tile id=tile><template shadowrootmode=open><style>{HIT_SHADOW_CSS}</style><div id=inner style=\"width: {}px;\"></div>\
        <slot></slot></template><span id=tl>light</span></x-tile>",
        [8, 40][s[5] as usize], on(s[0], " ghost"), on(s[1], " low"), if s[4] == 1 { "Two words" } else { "Two" },
        TILE_WIDTH[s[3] as usize])
}

fn hit_script(k: usize, _old: u8, s: &[u8]) -> String {
    let on = s[k] == 1;
    match k {
        0 => format!("$('over').classList.toggle('ghost',{on})"),
        1 => format!("$('over').classList.toggle('low',{on})"),
        2 => hit_after(s),
        3 => format!("$('tile').shadowRoot.getElementById('inner').style.setProperty('width','{}px')", TILE_WIDTH[s[k] as usize]),
        4 => format!("$('b2').firstChild.data='{}'", if on { "Two words" } else { "Two" }),
        _ => format!("$('stack').style.setProperty('margin-left','{}px')", [8, 40][s[k] as usize]),
    }
}

fn hit_after(s: &[u8]) -> String {
    match s[2] { 0 => "if(d.activeElement&&d.activeElement!==d.body)d.activeElement.blur()".into(), v => format!("$('in{v}').focus()") }
}

fn no_after(_: &[u8]) -> String { String::new() }

#[test]
fn selectors_pseudo_elements_has_and_scope_match_fresh_documents() {
    Scenario { name: "style", view: Size::new(400., 300.), knobs: &[2, 2, 2, 2, 2, 2, 2, 3, 3, 3, 2, 2, 2, 2, 3], pointer: &[],
        html: style_html, script: style_script, after: no_after }.run(6);
}

#[test]
fn shadow_slots_parts_and_host_match_fresh_documents() {
    Scenario { name: "shadow", view: Size::new(400., 300.), knobs: &[3, 2, 2, 2, 2, 2, 2, 2], pointer: &[],
        html: shadow_html, script: shadow_script, after: no_after }.run(6);
}

#[test]
fn container_queries_starting_style_and_content_visibility_match_fresh_documents() {
    Scenario { name: "container", view: Size::new(400., 300.), knobs: &[2, 2, 2, 2, 2, 3, 3, 2], pointer: &[],
        html: container_html, script: container_script, after: container_after }.run(6);
}

#[test]
fn flow_floats_margins_and_baselines_match_fresh_documents() {
    Scenario { name: "flow", view: Size::new(360., 400.), knobs: &[3, 2, 2, 2, 2, 3, 2, 2, 2, 2, 2], pointer: &[],
        html: flow_html, script: flow_script, after: no_after }.run(6);
}

#[test]
fn long_list_insertions_flex_and_grid_order_match_fresh_documents() {
    Scenario { name: "list", view: Size::new(360., 400.), knobs: &[4, 4, 4, 2, 2, 2, 3, 3, 2, 2, 3, 2, 3], pointer: &[],
        html: list_html, script: list_script, after: list_after }.run(6);
}

#[test]
fn anchored_overlays_and_negative_scroll_ranges_match_fresh_documents() {
    Scenario { name: "overlay", view: Size::new(320., 300.), knobs: &[3, 2, 2, 2, 2, 3, 2, 2, 2], pointer: &[],
        html: overlay_html, script: overlay_script, after: overlay_after }.run(6);
}

#[test]
fn stacking_fixed_sticky_3d_filters_and_svg_match_fresh_documents() {
    Scenario { name: "paint", view: Size::new(320., 400.), knobs: &[2, 2, 3, 2, 2, 2, 3, 3, 2, 2, 2, 2], pointer: &[],
        html: paint_html, script: paint_script, after: paint_after }.run(7);
}

#[test]
fn hit_testing_hover_and_focus_within_match_fresh_documents() {
    Scenario { name: "hit", view: Size::new(320., 400.), knobs: &[2, 2, 3, 2, 2, 2], pointer: &HIT_SPOTS,
        html: hit_html, script: hit_script, after: hit_after }.run(7);
}

// ---------------------------------------------------------------------------------------------
// History-dependent behaviour: the same inputs and turns replayed in a document that restyles and
// lays out everything on every turn.

enum Act {
    Js(&'static str),
    Move(f32, f32),
    Wait(u64),
}

struct Replay {
    live: Doc,
    mirror: Doc,
    view: Size,
    extra: &'static str,
    drift: usize,
}

impl Replay {
    fn new(html: &str, view: Size, extra: &'static str) -> Self {
        Self { live: Doc::load(html, view), mirror: Doc::load(html, view), view, extra, drift: 0 }
    }

    /// Gives both documents `act` and one rendering update; the mirror restyles everything.
    fn apply(&mut self, act: &Act) {
        self.mirror.page.invalidate_render_tree();
        for doc in [&mut self.live, &mut self.mirror] {
            match *act {
                Act::Js(js) => { doc.eval(&format!("{PRELUDE}{js}")); }
                Act::Move(x, y) => doc.input(WebInputEvent::MouseMove { x, y }),
                Act::Wait(ms) => doc.advance(ms),
            }
        }
        self.mirror.page.invalidate_render_tree();
        self.live.advance(0);
        self.mirror.advance(0);
    }

    fn snapshots(&mut self) -> (Snapshot, Snapshot) {
        (Snapshot::of(&mut self.live, self.view, self.extra), Snapshot::of(&mut self.mirror, self.view, self.extra))
    }

    fn step(&mut self, label: &str, act: &Act) {
        self.apply(act);
        let (live, mirror) = self.snapshots();
        self.drift += live.assert_same(&mirror, label);
    }

    /// For each seed a new pair of documents; the first takes the fixed actions, then every seed
    /// takes `steps` seeded picks from `pool`. `finish` sees each pair at the end.
    fn run(html: &str, view: Size, extra: &'static str, name: &str, prefix: &[Act], pool: &[Act], steps: usize,
        finish: impl Fn(&mut Replay, bool)) {
        let mut drift = 0;
        for (n, seed) in SEEDS.into_iter().enumerate() {
            let mut replay = Self::new(html, view, extra);
            let mut rng = Rng::new(seed, name);
            if n == 0 {
                for (i, act) in prefix.iter().enumerate() { replay.step(&format!("{name} fixed step {i}"), act); }
            }
            for step in 0..steps {
                let pick = rng.below(pool.len());
                replay.step(&format!("{name} seed {seed:#x} step {step}: action {pick}"), &pool[pick]);
            }
            finish(&mut replay, n == 0);
            drift += replay.drift;
        }
        assert_eq!(drift, 0, "{name}: replayed steps");
        eprintln!("ORACLE {name}: {} replayed steps equal at 1/64 px; {drift} lines differ below it", prefix.len() + steps * SEEDS.len());
    }
}

const ANIM_CSS: &str = "html{overflow-anchor:none}body{margin:0}\
.t{width:40px;height:20px;background:rgb(200,0,0);\
transition:width 200ms linear,background-color 200ms linear,transform 200ms ease-in-out}\
.t.on{width:140px;background:rgb(0,0,200);transform:translateX(30px)}.t.gone{display:none}\
.k{width:30px;height:30px;background:rgb(0,150,0)}.k.run{animation:spin 300ms linear 2 alternate}\
@keyframes spin{from{transform:rotate(0deg);opacity:1}to{transform:rotate(90deg);opacity:0.3}}\
.panel{display:none}.panel.open{display:block}\
.pop{transition:opacity 150ms linear;opacity:1;height:20px;background:rgb(60,160,90)}@starting-style{.pop{opacity:0}}\
.hv{width:60px;height:30px;background:rgb(200,200,200);transition:background-color 100ms linear}.hv:hover{background:rgb(255,200,0)}";

const ANIM_BODY: &str = "<div class=t id=t></div><div class=k id=k></div><div class=panel id=panel><div class=pop id=pop>pop</div></div>\
<div class=hv id=hv></div><div id=more></div><script>var log=[];\
['transitionrun','transitionstart','transitionend','transitioncancel','animationstart','animationiteration','animationend','animationcancel']\
.forEach(function(t){document.addEventListener(t,function(e){log.push(e.type+' '+e.target.id+' '+(e.propertyName||e.animationName)+' '+e.elapsedTime)})});\
</script>";

#[test]
fn transitions_and_animations_match_full_rebuild_replay() {
    let prefix = [
        Act::Js("$('t').classList.add('on')"), Act::Wait(50), Act::Js("$('t').classList.remove('on')"), Act::Wait(300),
        Act::Js("$('k').classList.add('run')"), Act::Wait(120), Act::Wait(400),
        Act::Js("$('panel').classList.add('open')"), Act::Wait(60),
        Act::Js("$('t').classList.add('on')"), Act::Wait(40), Act::Js("$('t').classList.add('gone')"), Act::Wait(16),
    ];
    let pool = [
        Act::Js("$('t').classList.toggle('on')"), Act::Js("$('t').classList.toggle('gone')"), Act::Js("$('k').classList.toggle('run')"),
        Act::Js("$('panel').classList.toggle('open')"),
        Act::Js("$('more').appendChild(mk('div','p'+$('more').children.length,'pop','new'))"),
        Act::Move(30., 75.), Act::Move(200., 140.), Act::Wait(16), Act::Wait(50), Act::Wait(120),
    ];
    let html = format!("<!doctype html><style>{ANIM_CSS}</style>{ANIM_BODY}");
    Replay::run(&html, Size::new(240., 160.), "log.join('\\n')", "animations", &prefix, &pool, 9, |replay, fixed| {
        if !fixed { return; }
        let log = replay.live.eval("log.join('\\n')");
        for event in ["transitionrun t width", "transitionstart t width", "transitioncancel t width", "transitionend t transform",
            "animationstart k spin", "animationiteration k spin", "animationend k spin", "transitionstart pop opacity"] {
            assert!(log.contains(event), "the fixed actions produce {event:?}:\n{log}");
        }
    });
}

/// A transform transition back to `none` ends at `none`, not at the identity matrix of its last
/// sample: the identity would make `#t` a stacking context that paints in a later phase, and a later
/// full restyle would take it as the before-change style and start a spurious transition.
#[test]
fn transform_transition_back_to_none_ends_at_none() {
    let html = format!("<!doctype html><style>{ANIM_CSS}</style>{ANIM_BODY}");
    let mut replay = Replay::new(&html, Size::new(240., 160.), "");
    for act in [Act::Js("$('t').classList.add('on')"), Act::Wait(50), Act::Js("$('t').classList.remove('on')"), Act::Wait(300)] {
        replay.apply(&act);
    }
    let query = "getComputedStyle($('t')).transform+' '+document.getAnimations().length";
    assert_eq!(replay.live.eval(query), "none 0", "live: the base value, no animation left");
    assert_eq!(replay.mirror.eval(query), "none 0", "reference: the base value");
    let (live, mirror) = replay.snapshots();
    assert!(live.canon.paint == mirror.canon.paint, "#t paints in the same phase");
    assert_eq!(live.canon.pixels.rgba, mirror.canon.pixels.rgba);
    replay.live.rebuild();
    assert_eq!(replay.live.eval(query), "none 0", "a full restyle starts no transition");
}

const OBSERVER_HTML: &str = "<!doctype html><style>body{margin:0}\
#a{width:200px;padding:4px;background:rgb(238,238,238)}#b{width:80%;padding:4px;background:rgb(221,221,221)}\
#c{height:20px;background:rgb(204,204,204)}#io{height:100px;overflow:auto;width:200px;position:relative}\
#pad{height:100px}#tg{height:100px;background:rgb(0,100,200)}#rest{height:300px}</style>\
<div id=a><div id=b><div id=c></div></div></div><div id=io><div id=pad></div><div id=tg></div><div id=rest></div></div>\
<script>var log=[],last={},$=function(i){return document.getElementById(i)};\
var ro=new ResizeObserver(function(es){log.push('ro '+es.map(function(e){var s=e.target.id+' '+e.contentRect.width+'x'+e.contentRect.height;last[e.target.id]=s;return s}).join(', '));\
es.forEach(function(e){if(e.target.id==='b'&&window.grow){window.grow=false;$('c').style.height=(parseFloat(getComputedStyle($('c')).height)+5)+'px'}\
if(e.target.id==='c'&&window.shrink){window.shrink=false;$('a').style.width='150px'}})});\
['a','b','c'].forEach(function(id){ro.observe($(id))});\
addEventListener('error',function(e){log.push('error '+e.message)});\
var io=new IntersectionObserver(function(es){es.forEach(function(e){var s='io '+e.target.id+' '+e.isIntersecting+' '+e.intersectionRatio.toFixed(3);\
last.io=s;log.push(s)})},{root:$('io'),threshold:[0.5]});io.observe($('tg'));</script>";

#[test]
fn observers_distinguish_repaint_registration_forced_layout_and_scroll() {
    let markup = "<!doctype html><style>body{margin:0;height:500px}#t{width:44px;height:20px}</style>
        <div id=t></div><script>
        var target=document.getElementById('t'), hits=[];
        var ro=new ResizeObserver(es=>hits.push('w'+es[0].devicePixelContentBoxSize[0].inlineSize));
        var io=new IntersectionObserver(es=>hits.push('i'+es[0].isIntersecting));
        function watch(){ro.observe(target,{box:'device-pixel-content-box'});io.observe(target)}
        watch()</script>";
    let mut doc = Doc::load(markup, Size::new(120., 60.));
    let mut check = |action: &str, expected: &str| {
        doc.eval(action);
        settle(&mut doc);
        assert_eq!(doc.eval("hits.splice(0).join(',')"), expected, "{action}");
    };
    check("0", "w44,itrue");
    check("target.style.background='green'", "");
    check("ro.disconnect();io.disconnect();watch()", "w44,itrue");
    check("target.style.width='54px';target.offsetWidth", "w54");
    check("target.style.transform='translateY(90px)'", "ifalse");
    check("scrollTo(0,70)", "itrue");
    doc.input(WebInputEvent::Resize { width: 120., height: 60., dpi: 2. });
    settle(&mut doc);
    assert_eq!(doc.eval("hits.join(',')"), "w108");
}

#[test]
fn resize_and_intersection_observers_match_full_rebuild_replay() {
    let view = Size::new(240., 300.);
    let prefix = [
        Act::Wait(16),
        // The target stays in the root while its visible part crosses half: 0.4 -> 0.6 -> 0.4.
        Act::Js("$('io').scrollTop=40"), Act::Wait(16), Act::Js("$('io').scrollTop=60"), Act::Wait(16),
        Act::Js("$('io').scrollTop=40"), Act::Wait(16),
        // b's callback grows c: the deeper b and c are delivered again in the same update, the
        // shallower a after a loop error in the next.
        Act::Js("window.grow=true;$('a').style.width='180px'"), Act::Wait(16),
        // c's callback shrinks a: the same, from the deepest target.
        Act::Js("window.shrink=true;$('c').style.height='30px'"), Act::Wait(16), Act::Wait(16),
    ];
    let pool = [
        Act::Js("$('a').style.width='170px'"), Act::Js("$('a').style.width='240px'"), Act::Js("$('b').style.width='60%'"),
        Act::Js("window.grow=true;$('b').style.width='90%'"), Act::Js("window.shrink=true;$('c').style.height='12px'"),
        Act::Js("$('io').scrollTop=30"), Act::Js("$('io').scrollTop=70"), Act::Js("$('io').scrollTop=0"),
        Act::Js("$('io').scrollTop=150"), Act::Wait(16),
    ];
    const LOOP: &str = "error ResizeObserver loop completed with undelivered notifications.";
    Replay::run(OBSERVER_HTML, view, "log.join('\\n')", "observers", &prefix, &pool, 9, |replay, fixed| {
        let log = replay.live.eval("log.join('\\n')");
        if fixed {
            let lines: Vec<&str> = log.lines().collect();
            for run in [&["io tg true 0.000", "io tg true 0.600", "io tg true 0.400"][..],
                &["ro a 180x28, b 144x20, c 144x20", "ro b 144x25, c 144x25", LOOP, "ro a 180x33"][..],
                &["ro a 180x38, b 144x30, c 144x30", "ro b 120x30, c 120x30", LOOP, "ro a 150x38"][..]] {
                assert!(lines.windows(run.len()).any(|w| w == run), "the log holds {run:?} in order:\n{log}");
            }
        }
        // The last size and intersection each observer reported are what a document built fresh
        // from the live DOM reports first.
        let html = format!("<!doctype html>{}", replay.live.eval("document.documentElement.outerHTML"));
        let scroll = replay.live.eval("$('io').scrollTop");
        let mut fresh = Doc::load(&html, view);
        fresh.eval(&format!("$('io').scrollTop={scroll};io.unobserve($('tg'));io.observe($('tg'))"));
        settle(&mut fresh);
        assert_eq!(replay.live.eval("JSON.stringify(last)"), fresh.eval("JSON.stringify(last)"),
            "last observations against a fresh document of the live DOM:\n{log}");
    });
}
