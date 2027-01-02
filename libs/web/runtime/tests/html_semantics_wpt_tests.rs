//! HTML semantics conformance: forms, controls, dialog, details, tables and
//! element attributes.
#![forbid(unsafe_code)]

use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::Duration;

const URL: &str = "https://app.example/";

fn page(html: &str) -> PageSession {
    let mut mock = MockTransport::default();
    let mut response = RawHttpResponse::new(200, html.as_bytes().to_vec());
    response.headers = vec![("content-type".into(), "text/html".into())];
    mock.insert("GET", &Url::parse(URL).unwrap(), response);
    let mut page = PageSession::with_transport(Size::new(800., 600.), RuntimeConfig::default(), mock);
    page.handle_command(PageCommand::Navigate { url: URL.into() }, &mut FixedTextMeasurer);
    page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(5));
    page
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    events.into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { value, .. }) => Some(value),
        _ => None,
    }).expect("EvalResult")
}

/// Runs each `(expression, expected)` case in a fresh `<body>` of `html` and
/// reports every mismatch.
fn check(html: &str, cases: &[(&str, &str)]) {
    let mut p = page("<!doctype html><body></body>");
    let fixture = format!("{html:?}");
    let mut failed = Vec::new();
    for (source, expected) in cases {
        let script = format!(
            "document.body.innerHTML = {fixture}; try {{ String(eval({source:?})) }} catch (e) {{ 'throw ' + e.name }}"
        );
        let got = eval(&mut p, &script);
        if got != *expected {
            failed.push(format!("{source}\n    got      {got}\n    expected {expected}"));
        }
    }
    assert!(failed.is_empty(), "{} of {} failed:\n{}", failed.len(), cases.len(), failed.join("\n"));
}

#[test]
fn form_members_reset_and_submission() {
    check(
        "<form id=f name=fm><input name=a value=1><input type=checkbox name=c checked><select name=s><option>x<option selected>y</select>\
<textarea name=t>hi</textarea><button name=b>go</button><fieldset name=fs><input name=in></fieldset><input type=image name=img></form><input form=f name=outside>",
        &[
            ("f.elements.length", "8"),
            ("f.length", "8"),
            ("f.elements.a.value", "1"),
            ("f.elements.namedItem('outside').name", "outside"),
            ("document.forms.fm === f", "true"),
            ("[f.action, f.method, f.enctype, f.encoding, f.target, f.name].join('|')", "https://app.example/|get|application/x-www-form-urlencoded|application/x-www-form-urlencoded||fm"),
            ("f.method = 'PosT'; f.method", "post"),
            ("f.method = 'dialog'; f.method", "dialog"),
            ("f.enctype = 'text/PLAIN'; f.enctype", "text/plain"),
            ("f.autocomplete", "on"),
            ("f.noValidate", "false"),
            ("f.acceptCharset = 'utf-8'; f.getAttribute('accept-charset')", "utf-8"),
            ("f.elements.a.value = 'z'; f.reset(); f.elements.a.value", "1"),
            ("f.elements.s.value = 'x'; f.reset(); f.elements.s.value", "y"),
            ("f.elements.t.value = 'x'; f.reset(); f.elements.t.value", "hi"),
            ("f.elements.c.checked = false; f.reset(); f.elements.c.checked", "true"),
            ("[...new FormData(f)].map(e=>e.join('=')).join('&')", "a=1&c=on&s=y&t=hi&in=&outside="),
            ("[...new FormData(f, f.elements.b)].map(e=>e[0]).join()", "a,c,s,t,b,in,outside"),
            ("new FormData(f, document.body)", "throw TypeError"),
            ("const d = new FormData(); d.append('\\uD800', '\\uDC00'); [...d][0].join('').split('').map(c=>c.charCodeAt(0)).join()", "65533,65533"),
            ("let s; f.onsubmit=e=>{s=e.submitter&&e.submitter.name; e.preventDefault()}; f.requestSubmit(f.elements.b); s", "b"),
            ("let s='none'; f.onsubmit=e=>{s=e.submitter; e.preventDefault()}; f.requestSubmit(); String(s)", "null"),
            ("f.requestSubmit(f.elements.a)", "throw TypeError"),
            ("const b=document.createElement('button'); document.body.append(b); f.requestSubmit(b)", "throw NotFoundError"),
            ("let n=0; f.addEventListener('reset', e=>{n++; e.preventDefault()}, {once:true}); f.elements.a.value='q'; f.reset(); n+','+f.elements.a.value", "1,q"),
            ("const o=f.appendChild(document.createElement('output')); o.textContent='d'; o.value='v'; f.reset(); o.textContent+o.defaultValue", "dd"),
            ("f.elements.s.selectedIndex=0; const before=new FormData(f).get('s'); f.reset(); before+f.elements.s.value+new FormData(f).get('s')", "xyy"),
        ],
    );
}

#[test]
fn constraint_validation() {
    check(
        "<form id=f><input id=r required><input id=e type=email><input id=n type=number min=1 max=10 step=2><input id=p pattern=[a-z]+><input id=u type=url>\
<input id=ro required readonly><input id=d required disabled><input id=h type=hidden><button id=b type=button></button><output id=o></output><fieldset id=fs></fieldset><select id=s required><option value=''>-</option><option>1</option></select><textarea id=t required></textarea></form>",
        &[
            ("[r.validity.valueMissing, r.validity.valid, r.checkValidity()].join()", "true,false,false"),
            ("r.value='x'; r.validity.valid", "true"),
            ("e.value='nope'; e.validity.typeMismatch", "true"),
            ("e.value='a@b'; e.validity.typeMismatch", "false"),
            ("e.multiple=true; e.value=' a@b , c@d '; e.value+'|'+e.validity.typeMismatch", "a@b,c@d|false"),
            ("u.value='nope'; u.validity.typeMismatch", "true"),
            ("u.value=' http://a/ '; u.value+'|'+u.validity.typeMismatch", "http://a/|false"),
            ("n.value='0'; [n.validity.rangeUnderflow, n.validity.stepMismatch].join()", "true,true"),
            ("n.value='11'; [n.validity.rangeOverflow, n.validity.stepMismatch].join()", "true,false"),
            ("n.value='4'; n.validity.stepMismatch", "true"),
            ("n.value='abc'; n.value", ""),
            ("p.value='1'; p.validity.patternMismatch", "true"),
            ("p.value='abc'; p.validity.patternMismatch", "false"),
            ("p.pattern='a|b'; p.value='ab'; p.validity.patternMismatch", "true"),
            ("p.pattern='['; p.value='ab'; p.validity.patternMismatch", "false"),
            ("[ro.willValidate, d.willValidate, h.willValidate, b.willValidate, r.willValidate].join()", "false,false,false,false,true"),
            ("[o.willValidate, fs.willValidate, o.checkValidity(), fs.checkValidity()].join()", "false,false,true,true"),
            ("r.setCustomValidity('bad'); [r.validity.customError, r.validationMessage].join()", "true,bad"),
            ("o.setCustomValidity('bad'); [o.validity.customError, o.validationMessage].join()", "true,"),
            ("r.validationMessage.length > 0", "true"),
            ("s.validity.valueMissing", "true"),
            ("s.selectedIndex=1; s.validity.valueMissing", "false"),
            ("t.validity.valueMissing", "true"),
            ("let n=[]; f.addEventListener('invalid', x=>n.push(x.target.id), true); f.checkValidity(); n.join()", "r,s,t"),
            ("f.reportValidity()", "false"),
            ("r.reportValidity()", "false"),
            ("r.validity === r.validity", "true"),
            ("Object.prototype.toString.call(r.validity)", "[object ValidityState]"),
            ("const v=r.validity; r.value='1'; v.valueMissing", "false"),
            ("r.matches(':invalid') + ',' + f.matches(':invalid') + ',' + fs.matches(':valid')", "true,true,true"),
            ("r.setCustomValidity('bad'); r.setCustomValidity(''); r.value='1'; r.validity.valid", "true"),
            ("n.type='date'; n.min='2020-01-02'; n.max='2020-01-10'; n.step='2'; n.value='2020-01-01'; [n.validity.rangeUnderflow, n.validity.stepMismatch].join()", "true,true"),
            ("n.type='time'; n.min='22:00'; n.max='02:00'; n.step='any'; n.value='12:00'; const a=n.validity.rangeUnderflow&&n.validity.rangeOverflow; n.value='23:00'; a+','+n.validity.valid", "true,true"),
            ("e.value='a@b'; e.pattern='.*@c'; e.validity.patternMismatch", "true"),
            ("s.multiple=true; s.selectedIndex=-1; s.validity.valueMissing", "true"),
            ("let n=0; r.addEventListener('invalid', x=>n+=x.bubbles?10:1); r.checkValidity(); r.reportValidity(); n", "2"),
        ],
    );
}

#[test]
fn input_value_modes_and_stepping() {
    check(
        "<input id=i>",
        &[
            ("i.type='bogus'; i.type", "text"),
            ("i.value='a\\r\\nb'; i.value", "ab"),
            ("i.type='color'; i.value", "#000000"),
            ("i.type='color'; i.value='#ABCDEF'; i.value", "#abcdef"),
            ("i.type='date'; i.value='2020-02-30'; i.value", ""),
            ("i.type='date'; i.value='2020-02-29'; i.valueAsNumber", "1582934400000"),
            ("i.type='date'; i.value='2020-02-29'; i.valueAsDate.toISOString()", "2020-02-29T00:00:00.000Z"),
            ("i.type='date'; i.valueAsNumber=0; i.value", "1970-01-01"),
            ("i.type='date'; i.valueAsDate=new Date(Date.UTC(2001,0,2)); i.value", "2001-01-02"),
            ("i.type='date'; i.value='2020-01-01'; i.stepUp(); i.value", "2020-01-02"),
            ("i.type='month'; i.value='2020-03'; i.valueAsNumber", "602"),
            ("i.type='week'; i.value='2020-W01'; i.valueAsNumber", "1577664000000"),
            ("i.type='time'; i.value='01:02'; i.valueAsNumber", "3720000"),
            ("i.type='time'; i.value='25:00'; i.value", ""),
            ("i.type='time'; i.value='10:00'; i.stepUp(); i.value", "10:01"),
            ("i.type='datetime-local'; i.value='2020-01-01 10:30:00'; i.value", "2020-01-01T10:30"),
            ("i.type='number'; i.value='5'; i.valueAsNumber", "5"),
            ("i.type='number'; i.valueAsNumber", "NaN"),
            ("i.type='number'; i.valueAsNumber=2.5; i.value", "2.5"),
            ("i.type='number'; i.valueAsNumber=Infinity", "throw TypeError"),
            ("i.valueAsNumber=1", "throw InvalidStateError"),
            ("i.valueAsDate", "null"),
            ("i.stepUp()", "throw InvalidStateError"),
            ("i.type='number'; i.stepUp(); i.value", "1"),
            ("i.type='number'; i.step='any'; i.stepUp()", "throw InvalidStateError"),
            ("i.type='number'; i.min=0; i.max=10; i.step=3; i.value='1'; i.stepUp(); i.value", "3"),
            ("i.type='number'; i.min=0; i.max=10; i.step=3; i.value='9'; i.stepUp(5); i.value", "9"),
            ("i.type='number'; i.step=0.1; i.value='0.2'; i.stepUp(); i.value", "0.3"),
            ("i.type='range'; i.value", "50"),
            ("i.type='range'; i.value='200'; i.value", "100"),
            ("i.type='range'; i.min=0; i.max=10; i.value='abc'; i.value", "5"),
            ("i.type='range'; i.stepDown(2); i.value", "48"),
            ("i.type='text'; i.value='hello'; i.setSelectionRange(1,3); [i.selectionStart,i.selectionEnd,i.selectionDirection].join()", "1,3,none"),
            ("i.type='text'; i.value='hello'; i.select(); [i.selectionStart,i.selectionEnd].join()", "0,5"),
            ("i.type='text'; i.value='hello'; i.setRangeText('X',1,3); i.value", "hXlo"),
            ("i.type='text'; i.value='hello'; i.setRangeText('X',3,1)", "throw IndexSizeError"),
            ("i.type='number'; i.selectionStart", "null"),
            ("i.type='number'; i.selectionStart=1", "throw InvalidStateError"),
            ("i.type='checkbox'; i.value", "on"),
            ("i.type='file'; i.value", ""),
            ("i.type='file'; i.value='x'", "throw InvalidStateError"),
            ("i.files", "null"),
            ("i.defaultValue='d'; i.value", "d"),
            ("i.value='v'; i.setAttribute('value','d'); i.value+i.defaultValue", "vd"),
            ("i.defaultChecked=true; i.type='checkbox'; i.checked", "true"),
            ("[i.size, i.maxLength, i.minLength, i.width, i.height].join()", "20,-1,-1,0,0"),
            ("i.size=0", "throw IndexSizeError"),
            ("i.maxLength=-2", "throw IndexSizeError"),
            ("i.list", "null"),
            ("const c=i.cloneNode(); i.value='k'; i.cloneNode().value", "k"),
            ("i.type='month'; i.value='2020-12'; i.stepUp(); i.value", "2021-01"),
            ("i.type='week'; i.value='2020-W53'; i.stepUp(); i.value", "2021-W01"),
            ("i.type='week'; i.value='2021-W53'; i.value", ""),
            ("i.type='datetime-local'; i.value='2020-12-31T23:59'; i.stepUp(); i.value", "2021-01-01T00:00"),
            ("i.type='month'; i.value='2001-03'; i.valueAsDate.toISOString().slice(0,10)", "2001-03-01"),
            ("i.type='number'; i.value='1.5e2'; i.valueAsNumber", "150"),
            ("i.type='number'; i.value='+1'; i.value", ""),
            ("i.type='number'; i.min=1; i.value='4'; i.step=2; i.stepDown(); i.value", "3"),
            ("i.type='text'; i.value='abcdef'; i.setSelectionRange(1,4); i.setRangeText('XY'); [i.value,i.selectionStart,i.selectionEnd].join()", "aXYef,1,3"),
            ("i.value=null; i.value", ""),
        ],
    );
}

#[test]
fn select_textarea_output_label_meter() {
    check(
        "<form id=f><label id=l for=s>L</label><select id=s name=s><option value=a>A</option><optgroup label=g><option id=o2> B  b </option></optgroup></select>\
<textarea id=t>ab\ncd</textarea><output id=o for='s t'>def</output><label id=l2><input id=i></label><datalist id=dl><option value=1></datalist><meter id=m></meter><progress id=pr></progress><input id=li list=dl></form>",
        &[
            ("[s.length, s.options.length, s.selectedIndex, s.value, s.type].join()", "2,2,0,a,select-one"),
            ("s.selectedIndex=1; s.value", "B b"),
            ("s.value='zz'; s.selectedIndex+'|'+s.value", "-1|"),
            ("s.selectedOptions.length + s.selectedOptions[0].value", "1a"),
            ("s.remove(0); s.length+s.value", "1B b"),
            ("s.length=0; s.length+','+s.selectedIndex", "0,-1"),
            ("s.item(0).value + s.namedItem('o2').text", "aB b"),
            ("s.multiple=true; s.type", "select-multiple"),
            ("[o2.text, o2.value, o2.label, o2.index, o2.form.id].join()", "B b,B b,B b,1,f"),
            ("o2.selected=true; s.value+'|'+o2.defaultSelected", "B b|false"),
            ("new Option().outerHTML", "<option></option>"),
            ("[t.value, t.defaultValue, t.textLength, t.type, t.rows, t.cols].join()", "ab\ncd,ab\ncd,5,textarea,2,20"),
            ("t.value='x\\r\\ny'; t.value+t.textLength", "x\ny3"),
            ("t.value='q'; t.defaultValue='r'; t.value+t.textContent", "qr"),
            ("t.textContent='n'; t.value", "n"),
            ("[o.value, o.defaultValue, o.type, o.htmlFor.value, o.htmlFor.length].join()", "def,def,output,s t,2"),
            ("o.value='v'; o.value+o.defaultValue+o.textContent", "vdefv"),
            ("o.value='v'; f.reset(); o.value", "def"),
            ("[l.control.id, l.htmlFor, l.form.id, l2.control.id].join()", "s,s,f,i"),
            ("s.labels.length+','+s.labels[0].id+','+i.labels[0].id", "1,l,l2"),
            ("let n=0; i.type='checkbox'; l2.click(); i.checked", "true"),
            ("[dl.options.length, dl.options[0].value, li.list.id].join()", "1,1,dl"),
            ("[m.value,m.min,m.max,m.low,m.high,m.optimum].join()", "0,0,1,0,1,0.5"),
            ("m.max=10; m.value=20; m.value+','+m.getAttribute('value')", "10,20"),
            ("m.value=NaN", "throw TypeError"),
            ("[pr.value,pr.max,pr.position].join()", "0,1,-1"),
            ("pr.max=4; pr.value=1; pr.position", "0.25"),
            ("m.labels.length + pr.labels.length", "0"),
            ("s.selectedIndex=1; s.options[0].selected=true; s.value", "a"),
            ("s.length=4; s.length+','+s.value", "4,a"),
            ("s.length=1; s.length", "1"),
            ("const o=document.createElement('option'); o.value='n'; o.selected=true; s.appendChild(o); s.value", "n"),
            ("m.min=2; m.max=4; m.low=0; m.high=9; [m.value,m.low,m.high,m.optimum].join()", "2,2,4,3"),
            ("pr.value=5; pr.max=-1; [pr.value,pr.max].join()", "1,1"),
            ("dl.options === dl.options", "true"),
        ],
    );
}

#[test]
fn dialog_details_and_popover() {
    check(
        "<dialog id=d></dialog><details id=a name=g><summary id=sm>s</summary></details><details id=b name=g></details><div id=p popover>x</div><button id=btn popovertarget=p>t</button>",
        &[
            ("d.show(); [d.open, d.returnValue].join()", "true,"),
            ("d.show(); d.close('r'); [d.open, d.returnValue].join()", "false,r"),
            ("d.close('r'); d.returnValue", ""),
            ("d.showModal(); d.matches(':modal')", "true"),
            ("d.show(); d.showModal()", "throw InvalidStateError"),
            ("d.showModal(); d.show()", "throw InvalidStateError"),
            ("d.showModal(); d.requestClose('q'); d.open+d.returnValue", "falseq"),
            ("d.open=true; d.hasAttribute('open')", "true"),
            ("a.open=true; b.open=true; [a.open,b.open].join()", "false,true"),
            ("sm.click(); a.open", "true"),
            ("a.name", "g"),
            ("p.showPopover(); p.matches(':popover-open')", "true"),
            ("btn.popoverTargetElement === p", "true"),
            ("btn.popoverTargetAction", "toggle"),
            ("let e=[]; p.addEventListener('beforetoggle', x=>e.push(x.oldState+x.newState)); p.showPopover(); e.join()", "closedopen"),
            ("let n=0; p.addEventListener('beforetoggle', x=>x.preventDefault()); p.showPopover(); p.matches(':popover-open')", "false"),
            ("[p.popover, d.popover].join()", "auto,"),
            ("p.popover='HINT'; p.popover", "hint"),
            ("p.popover='bogus'; p.popover", "manual"),
            ("const x=d; x.remove(); x.showModal()", "throw InvalidStateError"),
            ("d.showModal(); d.addEventListener('cancel', e=>e.preventDefault()); d.requestClose('q'); d.open+d.returnValue", "true"),
            ("a.open=true; b.open=true; a.open=true; [a.open,b.open].join()", "true,false"),
            ("p.togglePopover()+','+p.togglePopover()", "true,false"),
        ],
    );
}

#[test]
fn table_sections_rows_and_cells() {
    check(
        "<table id=t><caption>c</caption><thead><tr id=h></tr></thead><tbody id=tb><tr id=r><td>1</td><th id=th>2</th></tr></tbody><tfoot><tr></tr></tfoot></table>",
        &[
            ("[t.rows.length, t.tBodies.length, t.caption.tagName, t.tHead.tagName, t.tFoot.tagName].join()", "3,1,CAPTION,THEAD,TFOOT"),
            ("t.createCaption() === t.caption", "true"),
            ("t.deleteCaption(); t.caption", "null"),
            ("t.deleteCaption(); t.createCaption(); t.firstChild.tagName", "CAPTION"),
            ("t.deleteTHead(); t.createTHead(); t.children[1].tagName", "THEAD"),
            ("t.deleteTFoot(); t.createTFoot(); t.lastChild.tagName", "TFOOT"),
            ("t.createTBody(); t.tBodies.length + t.children[3].tagName", "2TBODY"),
            ("const c=document.createElement('caption'); t.caption=c; t.firstChild===c && t.querySelectorAll('caption').length", "1"),
            ("t.tHead=document.createElement('tfoot')", "throw HierarchyRequestError"),
            ("t.tHead=null; t.tHead", "null"),
            ("t.caption=document.createElement('div')", "throw TypeError"),
            ("t.insertRow(); t.rows.length+t.rows[3].parentNode.tagName", "4TFOOT"),
            ("t.insertRow(0).parentNode.tagName", "THEAD"),
            ("t.insertRow(5)", "throw IndexSizeError"),
            ("t.insertRow(-2)", "throw IndexSizeError"),
            ("t.innerHTML=''; t.insertRow(); t.firstChild.tagName+t.rows.length", "TBODY1"),
            ("t.deleteRow(-1); t.rows.length", "2"),
            ("t.deleteRow(9)", "throw IndexSizeError"),
            ("tb.insertRow().sectionRowIndex", "1"),
            ("[r.rowIndex, r.sectionRowIndex, r.cells.length, th.cellIndex].join()", "1,0,2,1"),
            ("r.insertCell(0).cellIndex + ',' + r.cells.length", "0,3"),
            ("r.insertCell(4)", "throw IndexSizeError"),
            ("r.deleteCell(-1); r.cells.length", "1"),
            ("[th.colSpan, th.rowSpan, th.headers, th.abbr, th.scope].join()", "1,1,,,"),
            ("th.colSpan=0; th.colSpan", "1"),
            ("th.setAttribute('colspan','5000'); th.colSpan", "1000"),
            ("th.scope='ROW'; th.scope", "row"),
            ("t.rows === t.rows", "true"),
            ("t.tBodies === t.tBodies", "true"),
        ],
    );
}

#[test]
fn global_attributes_and_dataset() {
    check(
        "<div id=d data-foo-bar=1><span id=s></span></div><a id=a href=x>l</a>",
        &[
            ("d.dataset.fooBar", "1"),
            ("d.dataset.bazQux=2; d.getAttribute('data-baz-qux')", "2"),
            ("delete d.dataset.fooBar; d.hasAttribute('data-foo-bar')", "false"),
            ("d.dataset['a-b']=1", "throw SyntaxError"),
            ("Object.keys(d.dataset).join()", "fooBar"),
            ("'fooBar' in d.dataset", "true"),
            ("d.dataset === d.dataset", "true"),
            ("Object.prototype.toString.call(d.dataset)", "[object DOMStringMap]"),
            ("[d.hidden, d.inert, d.title, d.lang, d.dir, d.accessKey].join()", "false,false,,,,"),
            ("d.hidden=true; d.getAttribute('hidden')", ""),
            ("d.hidden='until-found'; d.hidden", "until-found"),
            ("d.inert=true; d.hasAttribute('inert')", "true"),
            ("d.dir='RTL'; d.dir", "rtl"),
            ("d.dir='x'; d.dir", ""),
            ("[d.translate, d.draggable, d.spellcheck, a.draggable].join()", "true,false,true,true"),
            ("d.translate=false; d.getAttribute('translate')+s.translate", "nofalse"),
            ("[d.contentEditable, d.isContentEditable].join()", "inherit,false"),
            ("d.contentEditable='true'; [d.contentEditable, s.isContentEditable].join()", "true,true"),
            ("d.contentEditable='plaintext-only'; d.contentEditable", "plaintext-only"),
            ("d.contentEditable='zzz'", "throw SyntaxError"),
            ("d.tabIndex+','+a.tabIndex", "-1,0"),
            ("d.autocapitalize='on'; d.autocapitalize", "sentences"),
            ("d.inputMode='NUMERIC'; d.inputMode", "numeric"),
            ("d.enterKeyHint='go'; d.enterKeyHint", "go"),
            ("d.nonce='n'; d.nonce", "n"),
            ("d.autofocus", "false"),
            ("d.innerText='a\\nb'; d.innerHTML", "a<br>b"),
            ("d.outerText='z'; document.body.firstChild.data", "z"),
            ("d.attributes.length", "2"),
            ("d.attributes['data-foo-bar'].value", "1"),
            ("d.attributes[0].ownerElement === d", "true"),
            ("d.getAttributeNames().join()", "id,data-foo-bar"),
            ("d.toggleAttribute('x')+','+d.toggleAttribute('x')", "true,false"),
            ("d.setAttribute('a b','1')", "throw InvalidCharacterError"),
            ("const n=document.createAttribute('Q'); n.value='1'; d.setAttributeNode(n); d.getAttribute('q')", "1"),
            ("d.innerText=''; d.childNodes.length", "0"),
            ("s.outerText='x\\ny'; d.innerHTML", "x<br>y"),
            ("d.tabIndex=3; d.tabIndex", "3"),
            ("d.hidden='until-found'; d.hidden=false; d.hasAttribute('hidden')", "false"),
            ("d.translate=false; s.translate", "false"),
            ("typeof document.body.innerText", "string"),
        ],
    );
}

#[test]
fn unsafe_html_setters_place_parsed_markup() {
    let outer = "Array.from(document.body.childNodes, n => n.outerHTML).join('')";
    check(
        "<div id=d><b>1</b></div>",
        &[
            (&format!("d.appendHTMLUnsafe('<i>2</i>'); {outer}"), "<div id=\"d\"><b>1</b><i>2</i></div>"),
            (&format!("d.prependHTMLUnsafe('<i>0</i>'); {outer}"), "<div id=\"d\"><i>0</i><b>1</b></div>"),
            (&format!("d.beforeHTMLUnsafe('<i>a</i>'); d.afterHTMLUnsafe('<i>z</i>'); {outer}"), "<i>a</i><div id=\"d\"><b>1</b></div><i>z</i>"),
            (&format!("d.replaceWithHTMLUnsafe('<p>r</p>'); {outer}"), "<p>r</p>"),
            ("document.documentElement.afterHTMLUnsafe('x')", "throw NoModificationAllowedError"),
        ],
    );
}

#[test]
fn template_for_patches_a_marker_made_by_script() {
    let mut p = page(
        "<!doctype html><body><div id=d></div><script>d.append(document.createProcessingInstruction('marker', 'name=\"x\"'))</script>\
<template for=x>ok</template>",
    );
    assert_eq!(eval(&mut p, "d.textContent"), "ok");
}

#[test]
fn unsafe_fragment_scripts_run_only_on_request_after_replacement() {
    let mut p = page("<!doctype html><body><div id=box></div>");
    let order = eval(&mut p, r#"var log = [];
        box.setHTMLUnsafe('<script>log.push("inert")</script>');
        box.setHTMLUnsafe('<script>log.push(document.getElementById("last").id);document.getElementById("skip").remove()</script>'
            + '<script id=skip>log.push("removed")</script><div id=last></div>', {runScripts:true});
        box.setHTMLUnsafe('<div><template shadowrootmode=open><script>log.push("shadow")</script></template></div>', {runScripts:true});
        box.firstChild.shadowRoot.setHTMLUnsafe('<script>log.push("root")</script>', {runScripts:true});
        log.join()"#);
    assert_eq!(order, "last,shadow,root");
    assert_eq!(eval(&mut p, r#"try {
        box.setHTMLUnsafe('<script>log.push("filtered")</script>', {runScripts:true,sanitizer:{removeElements:["script"]}});
    } catch (e) { log.push(e.name) }
    log.join()"#), "last,shadow,root,NotSupportedError");
}

#[test]
fn stream_html_writables_parse_chunks_into_place() {
    let mut p = page("<!doctype html><body><div id=d><?start name=\"x\"?>old<?end?></div><div id=e><b>1</b></div></body>");
    eval(&mut p, "window.done = (async () => { \
        const write = async (w, ...chunks) => { const writer = w.getWriter(); for (const c of chunks) await writer.write(c); await writer.close(); }; \
        await write(document.body.streamAppendHTMLUnsafe(), '<template for=\"x\">', 'ne', 'w</template>'); \
        await write(e.streamPrependHTMLUnsafe(), '<i>0', '</i>'); \
        await write(e.firstChild.streamAfterHTMLUnsafe(), '<u>a</u>'); \
        await write(e.lastChild.streamReplaceWithHTMLUnsafe(), '<s>2</s><script>window.ran = 1</script>'); \
    })(); 0");
    assert_eq!(eval(&mut p, "d.innerHTML"), "new");
    assert_eq!(eval(&mut p, "e.innerHTML + ' ' + window.ran"), "<i>0</i><u>a</u><s>2</s><script>window.ran = 1</script> undefined");
    eval(&mut p, "const w = e.streamHTMLUnsafe({runScripts: true}).getWriter(); w.write('<script>window.ran = 2</script>'); w.close(); 0");
    assert_eq!(eval(&mut p, "e.childNodes.length + ' ' + window.ran"), "1 2");
}

#[test]
fn image_priorities_and_contextual_instructions() {
    check(
        "",
        &[
            ("const i = new Image(); i.fetchPriority = 'HIGH'; i.fetchPriority + ' ' + i.getAttribute('fetchpriority')", "high HIGH"),
            ("document.createElement('link').fetchPriority", "auto"),
            ("String(new Range().createContextualFragment('<?other x?>').firstChild.nodeType)", "7"),
        ],
    );
}

#[test]
fn element_reflection_uses_the_interface_and_live_content_attributes() {
    check("<table id=tbl><tr><td id=cell></td></tr></table><ol id=list><li id=item></li></ol><q id=quote></q>", &[
        ("cell.ch='x'; cell.chOff=7; cell.noWrap='false'; [cell.getAttribute('char'), cell.getAttribute('charoff'), cell.hasAttribute('nowrap')].join()", "x,7,true"),
        ("tbl.cellPadding=null; tbl.border=null; cell.bgColor=undefined; [tbl.getAttribute('cellpadding')==='', tbl.border, cell.bgColor].join()", "true,null,undefined"),
        ("const d=Object.getOwnPropertyDescriptor(HTMLTableCellElement.prototype,'ch'); [d.enumerable,d.configurable,d.get.length,d.set.length].join()", "true,true,0,1"),
        ("Object.getOwnPropertyDescriptor(HTMLTableCellElement.prototype,'ch').set.call(tbl,{toString(){throw new RangeError()}})", "throw TypeError"),
        ("Object.getOwnPropertyDescriptor(HTMLTableCellElement.prototype,'ch').get.call(Object.create(HTMLTableCellElement.prototype))", "throw TypeError"),
        ("list.setAttribute('start',' -7px'); item.value=4294967294; [list.start,item.value,item.getAttribute('value')].join()", "-7,-2,-2"),
        ("list.setAttribute('start','2147483648'); list.reversed=true; [list.start,list.getAttribute('reversed')===''].join()", "1,true"),
        ("const before=quote.cite; quote.cite=''; const base=quote.cite; quote.cite='x'; [before,base,quote.cite,quote.getAttribute('cite')].join()", ",https://app.example/,https://app.example/x,x"),
    ]);
}

#[test]
fn reflected_keywords_sizes_and_numbers_preserve_web_idl_conversions() {
    check("<img id=im><video id=vid></video><textarea id=ta></textarea><progress id=bar></progress><canvas id=cv></canvas>", &[
        ("im.decoding='SYNC'; im.loading='later'; vid.loading='LAZY'; [im.decoding,im.loading,vid.loading,vid.getAttribute('loading')].join()", "sync,eager,lazy,LAZY"),
        ("vid.crossOrigin=''; const v=vid.crossOrigin; vid.crossOrigin=undefined; [v,vid.crossOrigin===null,vid.hasAttribute('crossorigin')].join()", "anonymous,true,false"),
        ("ta.cols=0; ta.rows=-1; vid.width=-1; cv.height=-1; [ta.getAttribute('cols'),ta.getAttribute('rows'),vid.getAttribute('width'),cv.getAttribute('height')].join()", "20,2,0,150"),
        ("cv.setAttribute('width','-0'); vid.setAttribute('height',' +24px'); [cv.width,vid.height].join()", "0,24"),
        ("bar.setAttribute('max',' +1.e2%'); bar.setAttribute('value','2e-'); [bar.max,bar.value].join()", "100,2"),
        ("let n=0; bar.max={valueOf(){return ++n}}; [n,bar.max].join()", "1,1"),
    ]);
}

#[test]
fn reflected_attributes_keep_conversion_order_defaults_and_presence() {
    check(
        "<script id=sc></script><img id=im><source id=src><iframe id=fr></iframe><input id=box value=abcde>",
        &[
            ("[sc.crossOrigin === null, sc.charset, sc.referrerPolicy].join()", "true,,"),
            ("sc.crossOrigin='USE-CREDENTIALS'; sc.referrerPolicy='No-Referrer'; [sc.crossOrigin, sc.referrerPolicy].join()",
                "use-credentials,no-referrer"),
            ("sc.crossOrigin=' use-credentials '; sc.referrerPolicy='invalid'; [sc.crossOrigin, sc.referrerPolicy].join()", "anonymous,"),
            ("sc.charset=null; sc.crossOrigin=null; [sc.charset, sc.hasAttribute('crossorigin')].join()", "null,false"),
            ("im.crossOrigin='x'; im.referrerPolicy='Y'; src.media='print'; [im.crossOrigin, im.getAttribute('crossorigin'), im.referrerPolicy, im.getAttribute('referrerpolicy'), src.media].join()", "anonymous,x,,Y,print"),
            ("fr.frameBorder=0; fr.referrerPolicy='X'; [fr.getAttribute('frameborder'), fr.getAttribute('referrerpolicy')].join()", "0,X"),
            ("box.inert='false'; box.autofocus=true; box.inert=0; [box.inert, box.hasAttribute('autofocus')].join()", "false,true"),
            ("box.selectionEnd=4; box.selectionStart=2; box.selectionDirection='backward'; box.selectionEnd=1;               [box.selectionStart,box.selectionEnd,box.selectionDirection].join()", "1,1,backward"),
            ("box.setSelectionRange(1,5,'forward'); box.selectionDirection='other'; box.selectionStart=null;               [box.selectionStart,box.selectionEnd,box.selectionDirection].join()", "0,5,none"),
            ("Object.getOwnPropertyDescriptor(HTMLScriptElement.prototype,'charset').set.call({}, {toString(){ throw new RangeError() }})", "throw TypeError"),
            ("Object.getOwnPropertyDescriptor(HTMLScriptElement.prototype,'charset').set.call(sc, {toString(){ throw new RangeError() }})", "throw RangeError"),
            ("[document.createElement('applet').name, 'name' in Element.prototype, box.name].join()", ",false,"),
            ("Object.getOwnPropertyDescriptor(HTMLScriptElement.prototype,'charset').get.call({})", "throw TypeError"),
        ],
    );
}

#[test]
fn parent_and_child_methods_choose_the_anchor_before_moving_their_arguments() {
    check("<div id=p><i>a</i><i>b</i><i>c</i><i>d</i><i>e</i></div>", &[
        ("let [a,b,c,d,e] = p.children; c.before(a,b,c,'x'); p.textContent", "abcxde"),
        ("let [a,b,c,d,e] = p.children; b.after(c,d,b,'x'); p.textContent", "acdbxe"),
        ("let [a,b,c,d,e] = p.children; b.replaceWith(d,c,b,c); p.textContent", "adbce"),
        ("let [a,b,c] = p.children; p.prepend(c,'x',b); p.textContent", "cxbade"),
        ("let [a,b,c] = p.children; p.replaceChildren(c,'x',a,b,a); p.textContent", "cxba"),
        ("let [a,b,c] = p.children; a.after({toString(){b.remove(); return 'x'}}, b); p.textContent", "axbcde"),
        ("let n=document.createElement('i'); n.after({toString(){throw Error()}}); n.parentNode", "null"),
    ]);
}

#[test]
fn markup_context_survives_ranges_templates_and_adjacent_insertions() {
    check("<table id=t></table><template id=tpl></template>", &[
        ("t.insertAdjacentHTML('beforeend','<tr><td>r'); t.tBodies[0].rows[0].textContent", "r"),
        ("tpl.innerHTML='<i>a'; tpl.appendHTMLUnsafe('<b>b'); tpl.content.textContent", "ab"),
        ("let r=document.createRange(); r.selectNodeContents(t); r.createContextualFragment('<tr><td>a').firstChild.localName", "tbody"),
        ("let n=document.createElementNS('http://www.w3.org/2000/svg','svg'); n.insertAdjacentHTML('afterbegin','<path/>'); n.firstChild.namespaceURI", "http://www.w3.org/2000/svg"),
        ("document.documentElement.insertAdjacentHTML('beforebegin','<br>')", "throw NoModificationAllowedError"),
    ]);
}
