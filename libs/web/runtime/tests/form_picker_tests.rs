#![forbid(unsafe_code)]

use makepad_web_net::MockTransport;
use makepad_web_runtime::{embedded_navigation::FrameResponses, PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size, WebInputEvent};
use std::sync::Arc;

struct Page {
    session: PageSession,
    placement: Arc<FrameResponses>,
}

impl Page {
    fn new(html: &str) -> Self {
        let placement = Arc::new(FrameResponses::default());
        let config = RuntimeConfig { frame_responses: Some(placement.clone()), ..Default::default() };
        let mut session = PageSession::with_transport(Size::new(640., 480.), config, MockTransport::default());
        session.handle_command(PageCommand::LoadHtml { base_url: "https://forms.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
        session.poll_until_idle(&mut FixedTextMeasurer, std::time::Duration::from_secs(2));
        Self { session, placement }
    }

    fn js(&mut self, source: &str) -> String {
        let events = self.session.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
        events.into_iter().find_map(|e| {
            let RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) = e else { return None };
            assert!(ok, "{source} threw {value}");
            Some(value)
        }).unwrap()
    }

    fn send(&mut self, event: WebInputEvent) {
        self.session.handle_command(PageCommand::Input(event), &mut FixedTextMeasurer);
    }

    fn key(&mut self, key: &str, shift: bool) {
        self.send(WebInputEvent::KeyDown { key: key.into(), code: key.into(), shift, ctrl: false, alt: false, meta: false });
    }
}

#[test]
fn popup_selection_and_form_entries_share_the_option_collection() {
    let opts = (0..137).map(|i| format!("<option value=v{i}>Item {i}</option>")).collect::<String>();
    let mut page = Page::new(&format!("<form id=f><select id=s name=choice style='width:180px;height:40px'>{opts}</select></form>"));
    page.js("var seen=[]; s.oninput=()=>seen.push('input'); s.onchange=()=>seen.push('change')");
    page.send(WebInputEvent::MouseDown { x: 20., y: 20., button: 0, clicks: 1 });
    page.send(WebInputEvent::MouseUp { x: 20., y: 20., button: 0 });
    let picker = page.placement.take_form_picker().expect("trusted click opens select");
    assert_eq!(picker.options.len(), 137);
    assert_eq!(picker.options[136].label, "Item 136");
    assert!(page.placement.take_form_picker().is_none());
    assert_eq!(page.js("[s.selectedIndex,seen.length].join()"), "0,0");
    (picker.reply)(Some(136), None, vec![]);
    page.session.tick(false, &mut FixedTextMeasurer);
    assert_eq!(page.js("[s.selectedIndex,s.options[136].selected,new FormData(f).get('choice'),seen].join()"), "136,true,v136,input,change");
    assert_eq!(page.js("s.selectedIndex=-1; [s.selectedIndex,new FormData(f).has('choice')].join()"), "-1,false");
}

#[test]
fn keyboard_selection_skips_disabled_and_distinguishes_equal_values() {
    let mut page = Page::new("<select id=s><option value=x>A<option disabled>B<option value=x>C</select>");
    page.js("var changes=0; s.onchange=()=>changes++; s.focus()");
    page.key("ArrowDown", false);
    page.key("ArrowDown", false);
    assert_eq!(page.js("[s.selectedIndex,s.value,changes].join()"), "2,x,1");
    page.key("F4", false);
    let picker = page.placement.take_form_picker().unwrap();
    assert!(picker.options[2].selected && !picker.options[0].selected);
    assert!(picker.options[1].disabled);
    (picker.reply)(None, None, vec![]);
    page.session.tick(false, &mut FixedTextMeasurer);
    assert_eq!(page.js("[s.selectedIndex,changes].join()"), "2,1");
}

#[test]
fn picker_prompts_belong_to_their_live_placement() {
    let mut first = Page::new("<input id=p type=date>");
    let mut second = Page::new("<input id=p type=time>");
    for page in [&mut first, &mut second] {
        page.js("p.focus()");
        page.key("F4", false);
    }
    assert_eq!(second.placement.take_form_picker().unwrap().kind, "time");
    assert!(second.placement.take_form_picker().is_none());
    let placement = first.placement.clone();
    drop(first);
    assert!(placement.take_form_picker().is_none());
}

#[test]
fn typed_pickers_step_and_commit_on_user_activation_only() {
    let mut page = Page::new("<input id=p>");
    page.js("var edits=[]; p.oninput=()=>edits.push(p.value); p.onchange=()=>edits.push('change')");
    for (kind, initial, next) in [
        ("date", "2024-02-28", "2024-02-29"),
        ("time", "23:58", "23:59"),
        ("color", "#102030", "#112131"),
        ("number", "12", "13"),
    ] {
        page.js(&format!("p.type='{kind}'; p.value='{initial}'; p.focus(); edits.length=0"));
        assert_eq!(page.js("try {p.showPicker(); 'opened'} catch(e) {e.name}"), "NotAllowedError");
        assert!(page.placement.take_form_picker().is_none());
        page.key("F4", false);
        let picker = page.placement.take_form_picker().unwrap();
        assert_eq!(picker.kind, kind);
        assert_eq!(picker.value, initial);
        let value = (picker.step)(&picker.value, 1).unwrap();
        assert_eq!(value, next);
        (picker.reply)(None, Some(value), vec![]);
        page.session.tick(false, &mut FixedTextMeasurer);
        assert_eq!(page.js("edits.join()"), format!("{next},change"));
    }
}

#[test]
fn interactive_validation_focus_and_cancellation() {
    let mut page = Page::new("<form id=f><input id=a required><input id=b required></form>");
    assert_eq!(page.js("a.oninvalid=e=>e.preventDefault(); f.checkValidity()"), "false");
    assert_eq!(page.session.reported_validation(), None);
    assert_eq!(page.js("[f.reportValidity(),document.activeElement===b].join()"), "false,true");
    assert_eq!(page.session.reported_validation().unwrap().1, page.js("b.validationMessage"));
    assert_eq!(page.js("a.value=b.value='valid'; f.reportValidity()"), "true");
    assert_eq!(page.session.reported_validation(), None);
}

#[test]
fn modal_focus_wraps_through_shadow_tree_and_escape_unwinds_in_order() {
    let mut page = Page::new("<button id=before>before</button><dialog id=d><button id=a>A</button><div id=host></div></dialog>");
    page.js("var r=host.attachShadow({mode:'open'}); r.innerHTML='<button>B</button><div popover>details</div>'; before.focus(); d.showModal()");
    let first = page.session.top_layer_order();
    assert_eq!(first.len(), 1);
    page.js("r.lastChild.showPopover()");
    assert_eq!(page.session.top_layer_order().len(), 2);
    page.key("Escape", false);
    assert_eq!(page.session.top_layer_order(), first);
    page.key("Tab", false);
    assert_eq!(page.js("r.activeElement===r.firstChild"), "true");
    page.key("Tab", false);
    assert_eq!(page.js("before.focus(); document.activeElement===a"), "true");
    page.key("Escape", false);
    assert!(page.session.top_layer_order().is_empty());
    assert_eq!(page.js("!d.open && document.activeElement===before"), "true");
}

#[test]
fn dialog_submission_validates_before_restoring_focus() {
    let mut page = Page::new("<button id=prior>before</button><dialog id=d><form id=f method=dialog><input id=i required><button id=ok value=yes>OK</button></form></dialog>");
    assert_eq!(page.js("prior.focus(); d.showModal(); f.requestSubmit(ok); d.open && document.activeElement===i"), "true");
    assert!(page.session.reported_validation().is_some());
    assert_eq!(page.js("i.value='done'; f.requestSubmit(ok); [d.open,d.returnValue,document.activeElement===prior].join()"), "false,yes,true");
    assert!(page.session.top_layer_order().is_empty());
}

#[test]
fn picker_file_result_is_bound_to_the_original_control() {
    let mut page = Page::new("<input id=u type=file multiple>");
    page.js("u.focus()");
    page.key("Enter", false);
    let picker = page.placement.take_form_picker().unwrap();
    assert!(picker.multiple);
    (picker.reply)(None, None, vec![("picked.txt".into(), "text/plain".into(), Arc::from(&b"abc"[..]))]);
    page.session.tick(false, &mut FixedTextMeasurer);
    assert_eq!(page.js("[u.files.length,u.files[0].name,u.files[0].size,u.files[0].type].join()"), "1,picked.txt,3,text/plain");
    page.key("Enter", false);
    let picker = page.placement.take_form_picker().unwrap();
    page.js("u.replaceWith(u.cloneNode())");
    (picker.reply)(None, None, vec![("stale".into(), String::new(), Arc::from(&b"no"[..]))]);
    page.session.tick(false, &mut FixedTextMeasurer);
    assert_eq!(page.js("document.getElementById('u').files.length"), "0");
}
