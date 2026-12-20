#![forbid(unsafe_code)]

use super::c3_tests::{js, load, settle};

#[test]
fn c3p2_document_refs_skip_parens_in_quotes() {
    let mut style = makepad_web_css::BoxStyle::default();
    let raw = "http://x.test/f.svg?pipe=header(A,*)\0m#F";
    style.ext.get_or_insert_with(Default::default).filter_css =
        Some(format!(r##"url("{raw}") blur(1px) url(f.svg#a) url("#a")"##));
    assert_eq!(crate::tree_build::build_images::remote_document_urls(&style), [raw, "f.svg#a"]);
}

#[test]
fn c3p2_frame_background_modifiers() {
    let frame = br#"<!doctype html><style>div{background-image:url("g.png" integrity("sha256-x"))}</style><div>frame</div>"#;
    let mut page = load("<!doctype html><iframe src='f/frame.html'></iframe>", &[("f/frame.html","text/html",frame)]);
    settle(&mut page);
    let absolute = "https://example.test/f/g.png";
    let key = crate::page::css_urls::tagged_key(absolute, r#"integrity("sha256-x")"#);
    let index = page.host.page.pictures.background_urls.get(&key).expect("frame-relative background has an absolute tagged key");
    assert!(page.host.page.image_keys.iter().any(|((_,url,_,fetch),i)| url == absolute && !fetch.is_empty() && i == index));
}

#[test]
fn c3p2_top_layer_popover_and_modal_cascade() {
    let mut page = load("<!doctype html><style>body{margin:0;height:400px} #d::backdrop{background:rgb(0 0 0/.3)}</style>\
        <div id=p popover>menu</div><dialog id=d style='width:200px;height:100px;padding:0;border:0'><h1>Hi</h1></dialog>", &[]);
    settle(&mut page);
    // HTML §15.3.14: a closed popover is not rendered, and an open one is fixed in the top layer.
    assert_eq!(js(&mut page, "function props(e){let s=getComputedStyle(e);return [s.position,s.overlay,s.display].join(',')} props(p)"), "fixed,none,none");
    assert_eq!(js(&mut page, "p.showPopover(); props(p)"), "fixed,auto,block");
    assert_eq!(js(&mut page, "p.hidePopover(); props(p)+','+p.getBoundingClientRect().height"), "fixed,none,none,0");
    // HTML §15.3.3: a modal dialog is centred in the viewport above a backdrop that covers it.
    assert_eq!(js(&mut page, "d.showModal(); props(d)"), "fixed,auto,block");
    assert_eq!(js(&mut page, "let r=d.getBoundingClientRect(); [r.width,r.height,r.left*2+r.width==innerWidth,r.top*2+r.height==innerHeight].join(',')"),
        "200,100,true,true");
    assert_eq!(js(&mut page, "getComputedStyle(d,'::backdrop').backgroundColor"), "rgba(0, 0, 0, 0.3)");
    assert_eq!(js(&mut page, "document.elementFromPoint(2,2)===d && document.elementFromPoint(innerWidth/2,innerHeight/2).tagName"), "H1");
    assert_eq!(js(&mut page, "d.close(); props(d)+','+(document.elementFromPoint(2,2)===d)"), "absolute,none,none,false");
}

#[test]
fn c3p2_parser_hints_precede_layered_author_rules() {
    let mut page = load("<!doctype html><style>@layer theme { #layered { width:80px } #rollback { width:revert-layer } }</style>
        <iframe id=layered width=100 height=10 frameborder=0></iframe><iframe id=rollback width=90></iframe>", &[]);
    settle(&mut page);
    assert_eq!(js(&mut page, "[getComputedStyle(layered).width,getComputedStyle(layered).height,
        getComputedStyle(layered).borderTopWidth,getComputedStyle(rollback).width].join(',')"), "80px,10px,0px,90px");
}

#[test]
fn c3p2_select_add_remove() {
    let mut page = load("<select id=s><option>a</option><optgroup id=g><option>b</option></optgroup></select><div id=v></div>", &[]);
    settle(&mut page);
    let result = js(&mut page, "const sel = s; function labels(){return Array.from(s.options).map(o=>o.textContent).join('')} \
        s.add(new Option('c')); let end=labels(); s.add(new Option('d'),0); let start=labels(); \
        let o=new Option('e'); s.add(o,s.options[1]); let mid=labels(); s.remove(1); s.remove(99); \
        let kind;try{s.add(v)}catch(e){kind=e.name} let missing;try{s.add(o,v)}catch(e){missing=e.name} \
        let within=new Option('f');s.add(within,g.firstChild);let parent=within.parentNode===g; \
        within.remove();let after=labels();s.remove();[end,start,mid,after,kind,missing,parent,sel.isConnected].join('|')");
    assert_eq!(result, "abc|dabc|deabc|dabc|TypeError|NotFoundError|true|false");
}

#[test]
fn c3p2_part_cascade_contexts() {
    let mut page = load(r#"<style id=outer>
        #h::part(p){color:green;background-color:lime!important;width:9px;z-index:3}
        #h::part(p){z-index:revert-rule}
        @layer a{#h::part(p){order:1}} @layer b{#h::part(p){order:2}}
        @scope (#h){:scope::part(p){min-width:4px}} @scope (.elsewhere){::part(p){min-width:30px}}
        </style><div id=h></div><script>
        let root=h.attachShadow({mode:'open'});
        root.innerHTML='<style>span{display:block;color:blue;background-color:red!important}</style><span part=p style="width:1px">x</span>';
        let part=root.querySelector('span');</script>"#, &[]);
    settle(&mut page);
    assert_eq!(js(&mut page, "let s=getComputedStyle(part);[s.color,s.backgroundColor,s.width,s.order,s.zIndex,s.minWidth].join('|')"),
        "rgb(0, 128, 0)|rgb(255, 0, 0)|9px|2|3|4px");
    assert_eq!(js(&mut page, "outer.textContent='@layer b,a;'+outer.textContent; getComputedStyle(part).order"), "1");
}

#[test]
fn c3p2_part_never_in_own_tree() {
    let mut page = load(r#"<style>::part(label){order:7}</style><span part=label id=light></span><div id=h></div>
        <script>let root=h.attachShadow({mode:'open'});
        root.innerHTML='<style>::part(inner){order:9}</style><i part=inner></i>';</script>"#, &[]);
    settle(&mut page);
    assert_eq!(js(&mut page, "[getComputedStyle(light).order,getComputedStyle(root.querySelector('i')).order].join(',')"), "0,0");
}

#[test]
fn c3p2_part_attr_and_tree_counts() {
    let mut page = load(r#"<style>#h::part(p){--ink:attr(data-color type(<color>),red);color:var(--ink);z-index:sibling-index();order:sibling-count()}</style>
        <div id=h data-color=green></div><script>let root=h.attachShadow({mode:'open'});
        root.innerHTML='<i></i><i></i><span part=p data-color=purple></span>';let part=root.lastChild;</script>"#, &[]);
    settle(&mut page);
    assert_eq!(js(&mut page, "function props(){let s=getComputedStyle(part);return [s.color,s.zIndex,s.order].join('|')}props()"),
        "rgb(0, 128, 0)|1|1");
    assert_eq!(js(&mut page, "h.dataset.color='blue';props()"), "rgb(0, 0, 255)|1|1");
}

#[test]
fn c3p2_exportparts() {
    let mut page = load(r#"<style>#outer::part(inner-label){color:attr(data-ink type(<color>),red)}
        #outer::part(other){order:7} #outer::part(label){z-index:9}</style><div id=outer data-ink=green></div>
        <script>let r=outer.attachShadow({mode:'open'});r.innerHTML='<div exportparts="label:inner-label, other" data-ink=blue></div>';
        let inner=r.firstChild;let sr=inner.attachShadow({mode:'open'});sr.innerHTML='<span part="label other"></span>';
        let part=sr.firstChild;</script>"#, &[]);
    settle(&mut page);
    assert_eq!(js(&mut page, "function props(){let s=getComputedStyle(part);return [s.color,s.order,s.zIndex].join('|')} props()"),
        "rgb(0, 128, 0)|7|auto");
    assert_eq!(js(&mut page, "outer.dataset.ink='purple';inner.setAttribute('exportparts','label:inner-label');props()"),
        "rgb(128, 0, 128)|0|auto");
}

#[test]
fn c3p2_raw_computed() {
    let mut page = load("<style>#p{--v:a  b;--pad:1px  /* separator */2px;padding:var(--pad)}</style><div id=p><i id=c></i></div>", &[]);
    settle(&mut page);
    assert_eq!(js(&mut page, "let s=getComputedStyle(p);[s.getPropertyValue('--v'),getComputedStyle(c).getPropertyValue('--v'),
        s.paddingTop,s.paddingRight].join('|')"), "a  b|a  b|1px|2px");
    assert_eq!(js(&mut page, "p.style.setProperty('--v','x  /*keep*/ y');p.style.color='blue';
        [p.style.getPropertyValue('--v'),p.style.cssText.includes('x  /*keep*/ y')].join('|')"), "x  /*keep*/ y|true");
}

#[test]
fn c3p2_shadow_scope() {
    let mut page = load(r#"<div id=h class=card></div><script>
        let root=h.attachShadow({mode:'open'}); root.innerHTML='<style>        @scope (:host) { .a { z-index:1 } :scope { z-index:3 } }         @scope { :scope > .a { order:2 } }         @scope (:host(:is(.card))) { :scope > .a { width:7px } }         @scope (.card) { .a { order:9 } } body :host > .a { order:8 } :where(:host) {order:4}        </style><div class=a></div>'; let a=root.lastChild;</script>"#, &[]);
    settle(&mut page);
    assert_eq!(js(&mut page, "let s=getComputedStyle(a);[s.zIndex,getComputedStyle(h).zIndex,s.order,s.width,getComputedStyle(h).order].join('|')"),
        "1|3|2|7px|4");
}
