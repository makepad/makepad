//! Component pages: equal shadow trees share an engine, and an edit in or around one restyles
//! what it reaches, with the same result as from scratch.

use crate::page::frame_view::tests::{assert_renders_as, document, eval, load, page_of};
use crate::PageSession;

const PAGE: &str = "<!doctype html><style>
        body{margin:0} item-row{display:block;height:20px} .on{color:rgb(255,0,0)} .gone{display:none}
        item-row::part(label){text-decoration:underline} item-row:last-child::part(label){color:rgb(0,0,255)}
        #list > :first-child{font-weight:700}
    </style><div id=list></div><p id=after>after</p><script>
    const sheet = new CSSStyleSheet();
    sheet.replaceSync(`:host{font-size:10px} :host([done]) .label{color:rgb(0,128,0)} :host(.big){height:40px}
        :host(:nth-child(2)) .label{letter-spacing:2px} :host-context(.dark) .label{background:rgb(0,0,0)}
        .label{display:inline-block} .label.wide{width:80px} ::slotted(.hot){color:rgb(200,0,0)}
        .label + b{color:rgb(9,9,9)} slot[name=extra]{color:rgb(7,7,7)}`);
    const $ = id => document.getElementById(id), all = () => [...document.querySelectorAll('item-row')];
    const el = (tag, props, ...kids) => { const e = Object.assign(document.createElement(tag), props); e.append(...kids); return e; };
    function row(...kids) {
        const e = el('item-row', {}, ...kids);
        e.r = e.attachShadow({ mode: 'open' });
        e.r.adoptedStyleSheets = [sheet];
        e.r.innerHTML = '<span class=label part=label><slot></slot></span><slot name=extra><i>none</i></slot>';
        return e;
    }
    window.run = source => { const value = eval(source); document.body.offsetHeight; return String(value); };
    for (let i = 0; i < 12; i++) $('list').append(row('row ' + i, el('em', { textContent: '!' })));
    </script>";

#[test]
fn edits_around_shadow_trees_restyle_what_they_reach_as_the_full_pass_does() {
    // Each edit, and whether the rest of the document keeps its styles.
    let steps = [
        ("$('list').append(row('appended'))", true),
        ("$('list').insertBefore(row('first'), $('list').firstChild)", true),
        ("all()[3].setAttribute('done', '')", true),
        ("all()[3].removeAttribute('done')", true),
        ("all()[4].className = 'big'", true),
        ("all()[5].className = 'on'", true),
        ("all()[5].firstChild.data = 'other text'", true),
        ("all()[6].lastChild.className = 'hot'", true),
        ("all()[6].lastChild.slot = 'extra'", true),
        ("all()[6].lastChild.slot = 'nowhere'", true),
        ("all()[6].lastChild.slot = ''", true),
        ("all()[7].r.firstChild.className = 'label wide'", true),
        ("all()[7].r.firstChild.after(el('b', { textContent: 'bold' }))", true),
        ("all()[7].r.querySelector('b').remove()", true),
        ("all()[8].r.lastChild.remove()", true),
        ("all()[8].r.prepend(el('slot', {}))", true),
        ("all()[8].r.firstChild.remove()", true),
        ("all()[8].r.append(row('nested', el('em', { className: 'hot' })))", true),
        ("all()[8].r.lastChild.setAttribute('done', '')", true),
        ("all()[8].r.lastChild.firstChild.data = 'deeper'", true),
        ("$('list').className = 'dark'", true),
        ("$('list').className = ''", true),
        ("all()[9].className = 'gone'", true),
        ("all()[9].append('unseen'); all()[9].r.firstChild.className = 'label on'", true),
        ("all()[9].className = ''", true),
        ("all()[10].lastChild.className = 'gone'", true),
        ("$('list').lastChild.remove()", true),
        ("const a = all(); $('list').append(a[0], a[1])", true),
        ("$('list').replaceChildren(row('one'), row('two'), row('three'))", true),
        ("const old = el('div', {}, el('em', { textContent: 'taken' })); $('after').append(old); old.offsetHeight; \
          old.attachShadow({ mode: 'open' }).innerHTML = '<u>shown</u>'", true),
        ("$('after').lastChild.shadowRoot.prepend(el('style', { textContent: 'u{color:rgb(5,5,5)}' }))", false),
        ("sheet.insertRule('.label{color:rgb(6,6,6)}', sheet.cssRules.length)", false),
    ];
    for framed in [false, true] {
        let html = page_of(PAGE, framed);
        let (mut p, mut reference) = (load(&html), load(&html));
        for p in [&mut p, &mut reference] { eval(p, framed, "0"); }
        for (edit, local) in steps {
            let before = document(&p.host, framed).3;
            for p in [&mut p, &mut reference] { eval(p, framed, &format!("{{ {edit} }}")); }
            reference.invalidate_render_tree();
            eval(&mut reference, framed, "0");
            assert_renders_as(&p, &reference, framed, edit);
            assert_eq!(document(&p.host, framed).3 == before, local, "framed {framed}, {edit}: restyled in full");
        }
    }
}

#[test]
fn equal_shadow_trees_share_one_engine() {
    let mut p = load(PAGE);
    let engines = |p: &PageSession| {
        let engines = &p.host.shadow.shadow_engines;
        (engines.iter().count(), engines.values().count())
    };
    eval(&mut p, false, "0");
    assert_eq!(engines(&p), (12, 1));
    eval(&mut p, false, "for (let i = 0; i < 50; i++) $('list').append(row(i))");
    assert_eq!(engines(&p), (62, 1));
    // A tree whose rules differ has its own, until they are the same again.
    eval(&mut p, false, "window.own = el('style', { textContent: '.label{color:red}' }); all()[1].r.prepend(own)");
    assert_eq!(engines(&p), (62, 2));
    eval(&mut p, false, "own.remove(); $('list').replaceChildren(all()[0], all()[1])");
    eval(&mut p, false, "0");
    assert_eq!(engines(&p).1, 1);
    // A rule of the shared sheet changes them all.
    eval(&mut p, false, "sheet.replaceSync('.label{font-size:11px}')");
    assert_eq!(eval(&mut p, false, "all().map(e => getComputedStyle(e.r.firstChild).fontSize).join()"), "11px,11px");
    assert_eq!(engines(&p).1, 1);
}
