//! Live `contentEditable` editing and the Clipboard API, end to end through `PageCommand::Input`:
//! typing, breaks and deletion with their `beforeinput`/`input`, IME composition, directional
//! selection, `execCommand` with undo and redo, `ClipboardEvent` with its `DataTransfer` modes,
//! and `navigator.clipboard`'s secure-context, gesture and permission gates.
#![forbid(unsafe_code)]

use makepad_web_net::MockTransport;
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{
    ClipboardPayload, ClipboardReadPolicy, FixedTextMeasurer, MemoryClipboardHost, PageCommand, PageEvent, Size, WebInputEvent,
};
use std::sync::Arc;

const SECURE: &str = "https://edit.test/";
const STYLE: &str = "<style>body{margin:0} [contenteditable]{position:absolute;left:0;width:600px;height:80px;font:16px monospace}</style>";

struct Tab {
    page: PageSession,
    clip: Arc<MemoryClipboardHost>,
}

fn tab(base: &str, html: &str, policy: ClipboardReadPolicy) -> Tab {
    let clip = Arc::new(MemoryClipboardHost::default());
    let config = RuntimeConfig { clipboard_host: Some(clip.clone()), clipboard_read_policy: policy, ..RuntimeConfig::default() };
    let mut page = PageSession::with_transport(Size::new(800.0, 600.0), config, MockTransport::default());
    page.handle_command(PageCommand::LoadHtml { base_url: base.into(), html: format!("{STYLE}{html}") }, &mut FixedTextMeasurer);
    page.poll_until_idle(&mut FixedTextMeasurer, std::time::Duration::from_secs(2));
    Tab { page, clip }
}

impl Tab {
    fn send(&mut self, input: WebInputEvent) {
        self.page.handle_command(PageCommand::Input(input), &mut FixedTextMeasurer);
    }
    fn key(&mut self, key: &str, shift: bool, ctrl: bool, alt: bool) {
        let (key, code) = (key.to_string(), String::new());
        self.send(WebInputEvent::KeyDown { key: key.clone(), code: code.clone(), shift, ctrl, alt, meta: false });
        self.send(WebInputEvent::KeyUp { key, code, shift, ctrl, alt, meta: false });
    }
    fn typed(&mut self, text: &str) {
        self.send(WebInputEvent::TextInput { text: text.into() });
    }
    fn click(&mut self, x: f32, y: f32, clicks: u8) {
        self.send(WebInputEvent::MouseDown { x, y, button: 0, clicks });
        self.send(WebInputEvent::MouseUp { x, y, button: 0 });
    }
    fn eval(&mut self, source: &str) -> String {
        let events = self.page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
        let result = events.into_iter().find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => Some((ok, value)),
            _ => None,
        });
        match result.expect("an EvalJs result") {
            (true, value) => value,
            (false, error) => panic!("{source} threw {error}"),
        }
    }
    /// Takes the turns that settle promises and deliver clipboard reads.
    fn settle(&mut self) {
        for _ in 0..4 {
            self.page.tick(false, &mut FixedTextMeasurer);
        }
    }
    /// The page's `log` since the last call, joined with `|`.
    fn log(&mut self) -> String {
        self.eval("log.splice(0).join('|')")
    }
}

const LOGGING: &str = "<script>window.log = [];
for (const el of document.querySelectorAll('[contenteditable]')) {
  el.addEventListener('beforeinput', e => { log.push(el.id + ':before:' + e.inputType); if (window.block) e.preventDefault(); });
  el.addEventListener('input', e => log.push(el.id + ':input:' + e.inputType));
}</script>";

#[test]
fn contenteditable_typing_backspace_enter_and_plaintext_only() {
    let mut t = tab(SECURE, &format!("<div id=rich contenteditable=true style='top:0'></div>\
        <div id=plain contenteditable=plaintext-only style='top:200px'></div><p id=other>x</p>{LOGGING}"), ClipboardReadPolicy::DenyAll);
    assert_eq!(t.eval("[rich.isContentEditable, plain.isContentEditable, other.isContentEditable, rich.contentEditable, plain.contentEditable].join()"),
        "true,true,false,true,plaintext-only", "isContentEditable and contentEditable reflect the attribute");

    t.click(10.0, 10.0, 1);
    assert_eq!(t.eval("document.activeElement.id"), "rich", "a press in an editing host focuses it");
    t.typed("hello");
    t.key("Enter", false, false, false);
    assert_eq!(t.eval("rich.innerHTML"), "hello<div><br></div>", "Enter splits the line into a new block with a placeholder");
    t.typed("world");
    t.key("Enter", true, false, false);
    t.typed("x");
    assert_eq!(t.eval("rich.innerHTML"), "hello<div>world<br>x</div>", "Shift+Enter breaks the line inside the block");
    assert_eq!(t.log(), "rich:before:insertText|rich:input:insertText|rich:before:insertParagraph|rich:input:insertParagraph|\
        rich:before:insertText|rich:input:insertText|rich:before:insertLineBreak|rich:input:insertLineBreak|rich:before:insertText|rich:input:insertText",
        "every edit fires beforeinput then input with its inputType");

    t.key("Backspace", false, false, false);
    t.key("Backspace", false, false, false);
    assert_eq!(t.eval("rich.innerHTML"), "hello<div>world</div>", "Backspace deletes the character, then the line break");
    for _ in 0..5 { t.key("ArrowLeft", false, false, false); }
    t.key("Backspace", false, false, false);
    assert_eq!(t.eval("rich.textContent + '|' + rich.querySelectorAll('div').length"), "helloworld|0",
        "Backspace at a block's start merges it into the line before");
    t.key("Delete", false, false, false);
    assert_eq!(t.eval("rich.textContent"), "helloorld", "Delete removes the character after the caret");
    assert_eq!(t.eval("getSelection().anchorNode.data.slice(0, getSelection().anchorOffset)"), "hello", "the caret stays at the merge point");
    t.log();

    t.eval("window.block = true");
    t.typed("Z");
    t.key("Backspace", false, false, false);
    assert_eq!(t.eval("rich.textContent"), "helloorld", "a canceled beforeinput leaves the DOM alone");
    assert_eq!(t.log(), "rich:before:insertText|rich:before:deleteContentBackward", "a canceled edit fires no input");
    t.eval("window.block = false");

    t.click(10.0, 210.0, 1);
    t.typed("ab");
    t.key("Enter", false, false, false);
    t.typed("c");
    t.key("Enter", true, false, false);
    assert_eq!(t.eval("JSON.stringify(plain.innerHTML)"), "\"ab\\nc\\n\"", "plaintext-only takes Enter as a newline and no markup");
    assert_eq!(t.log(), "plain:before:insertText|plain:input:insertText|plain:before:insertLineBreak|plain:input:insertLineBreak|\
        plain:before:insertText|plain:input:insertText|plain:before:insertLineBreak|plain:input:insertLineBreak");
}

#[test]
fn contenteditable_ime_composition_and_word_selection() {
    let mut t = tab(SECURE, "<div id=ed contenteditable style='top:0'>hello world</div><script>window.log = [];
        for (const k of ['compositionstart', 'compositionupdate', 'compositionend']) ed.addEventListener(k, e => log.push(k + ':' + e.data));
        for (const k of ['beforeinput', 'input']) ed.addEventListener(k, e => log.push(k + ':' + e.inputType + ':' + e.isComposing));
        function at(i) { const r = document.createRange(); r.setStart(ed.firstChild, i); r.setEnd(ed.firstChild, i + 1);
            const b = r.getBoundingClientRect(); return [b.x + b.width / 4, b.y + b.height / 2].join(); }</script>",
        ClipboardReadPolicy::DenyAll);
    let o: Vec<f32> = t.eval("at(7)").split(',').map(|v| v.parse().unwrap()).collect();
    t.click(o[0], o[1], 1);
    assert_eq!(t.eval("getSelection().anchorOffset"), "7", "a press puts the caret at the character under it");
    t.click(o[0], o[1], 2);
    assert_eq!(t.eval("[getSelection().anchorOffset, getSelection().focusOffset, getSelection().toString()].join()"), "6,11,world",
        "a double press selects the word");

    t.key("End", false, false, false);
    t.send(WebInputEvent::CompositionStart);
    t.send(WebInputEvent::CompositionUpdate { text: "にほん".into() });
    assert_eq!(t.eval("ed.textContent"), "hello worldにほん", "the composition shows as it is typed");
    t.send(WebInputEvent::CompositionUpdate { text: "日本".into() });
    t.send(WebInputEvent::CompositionEnd { text: "日本".into() });
    assert_eq!(t.eval("ed.textContent + '|' + ed.childNodes.length"), "hello world日本|1", "the committed text is clean, in one text node");
    assert_eq!(t.log(), "compositionstart:|compositionupdate:にほん|beforeinput:insertCompositionText:true|input:insertCompositionText:true|\
        compositionupdate:日本|beforeinput:insertCompositionText:true|input:insertCompositionText:true|compositionend:日本");

    let sel = "[getSelection().anchorOffset, getSelection().focusOffset, getSelection().isCollapsed].join()";
    t.key("ArrowLeft", true, false, false);
    assert_eq!(t.eval(sel), "13,12,false", "Shift+ArrowLeft moves the focus back, the anchor stays");
    t.key("ArrowLeft", true, false, true);
    assert_eq!(t.eval(sel), "13,6,false", "Alt+Shift+ArrowLeft extends by a word");
    t.key("ArrowLeft", false, false, false);
    assert_eq!(t.eval(sel), "6,6,true", "ArrowLeft collapses a selection to its start");
    t.key("ArrowLeft", false, false, true);
    assert_eq!(t.eval(sel), "0,0,true", "Alt+ArrowLeft moves a word back");
    t.eval("getSelection().extend(ed.firstChild, 5)");
    t.eval("getSelection().modify('extend', 'forward', 'character')");
    assert_eq!(t.eval(&format!("{sel} + getSelection().toString()")), "0,6,falsehello ", "extend and modify move the focus");
}

#[test]
fn exec_command_gmail_docs_subset_and_undo_redo() {
    let mut t = tab(SECURE, "<div id=ed contenteditable style='top:0'>hello</div><script>window.log = [];
        ed.addEventListener('beforeinput', e => log.push('before'));
        ed.addEventListener('input', e => log.push(e.inputType));</script>", ClipboardReadPolicy::DenyAll);
    t.eval("ed.focus(); getSelection().collapse(ed.firstChild, 5)");
    assert_eq!(t.eval("[document.queryCommandSupported('bold'), document.queryCommandSupported('insertHTML'), document.queryCommandSupported('nope'),\
        document.queryCommandEnabled('bold')].join()"), "true,true,false,true");
    assert_eq!(t.eval("document.execCommand('insertText', false, ' world') + ed.innerHTML"), "truehello world", "insertText types at the caret");
    t.eval("getSelection().setBaseAndExtent(ed.firstChild, 6, ed.firstChild, 11); document.execCommand('bold')");
    assert_eq!(t.eval("ed.innerHTML + document.queryCommandState('bold')"), "hello <strong>world</strong>true", "bold wraps the selection");
    t.eval("document.execCommand('italic'); document.execCommand('underline')");
    assert_eq!(t.eval("ed.innerHTML"), "hello <strong><em><u>world</u></em></strong>");
    t.eval("document.execCommand('bold')");
    assert_eq!(t.eval("ed.innerHTML + [document.queryCommandState('bold'), document.queryCommandState('italic'), getSelection().toString()].join()"),
        "hello <em><u>world</u></em>false,true,world", "bold again unwraps, keeping the selection");
    t.eval("document.execCommand('undo')");
    assert_eq!(t.eval("ed.innerHTML + getSelection().toString()"), "hello <strong><em><u>world</u></em></strong>world", "undo restores DOM and selection");
    t.eval("document.execCommand('redo')");
    assert_eq!(t.eval("ed.innerHTML"), "hello <em><u>world</u></em>", "redo applies the edit again");

    t.eval("document.execCommand('selectAll'); document.execCommand('delete')");
    assert_eq!(t.eval("ed.innerHTML"), "", "selectAll then delete empties the host");
    t.eval("document.execCommand('insertHTML', false, '<i onclick=\"x()\">x</i><a href=\" javascript:alert(1)\">y</a><script>bad()</script>')");
    assert_eq!(t.eval("ed.innerHTML"), "<i>x</i><a>y</a>", "insertHTML drops scripts, handlers and javascript: URLs");
    t.eval("document.execCommand('undo'); document.execCommand('undo')");
    assert_eq!(t.eval("ed.innerHTML + '|' + getSelection().toString()"), "hello <em><u>world</u></em>|hello world",
        "two undos bring back the text and the selected-all state");
    t.eval("getSelection().collapse(ed.firstChild, 0); document.execCommand('bold'); document.execCommand('insertText', false, 'B')");
    assert_eq!(t.eval("ed.innerHTML"), "<strong>B</strong>hello <em><u>world</u></em>", "bold on a caret applies to what is typed next");
    assert_eq!(t.log(), "insertText|formatBold|formatItalic|formatUnderline|formatBold|historyUndo|historyRedo|deleteContentBackward|\
        insertFromPaste|historyUndo|historyUndo|insertText", "commands fire input (none for a caret's format toggle) and never beforeinput");
}

#[test]
fn clipboard_event_copy_cut_paste_and_data_transfer_modes() {
    let mut t = tab(SECURE, "<div id=ed contenteditable style='top:0'>hello world</div><script>window.log = []; window.later = null;
        document.addEventListener('copy', e => { if (window.custom) { e.clipboardData.setData('text/plain', 'custom'); e.preventDefault(); } });
        document.addEventListener('paste', e => { const d = e.clipboardData; later = d;
            log.push(d.getData('text/plain'), d.getData('text/html'), d.types.join(), d.items.length); if (window.cancel) e.preventDefault(); });
        ed.addEventListener('beforeinput', e => log.push(e.inputType + ':' + (e.dataTransfer ? e.dataTransfer.getData('text/plain') : '')));
        </script>", ClipboardReadPolicy::DenyAll);
    t.eval("ed.focus(); getSelection().setBaseAndExtent(ed.firstChild, 6, ed.firstChild, 11); window.custom = true");
    t.send(WebInputEvent::Copy);
    assert_eq!(t.clip.current(), ClipboardPayload::text("custom"), "a canceled copy writes what its listener set");
    t.eval("window.custom = false");
    t.send(WebInputEvent::Copy);
    assert_eq!(t.clip.current(), ClipboardPayload { text: Some("world".into()), html: Some("world".into()), png: None },
        "an uncanceled copy writes the selection");
    t.eval("getSelection().setBaseAndExtent(ed.firstChild, 0, ed.firstChild, 6)");
    t.send(WebInputEvent::Cut);
    assert_eq!((t.clip.current().text.as_deref(), t.eval("ed.textContent").as_str()), (Some("hello "), "world"), "cut writes and deletes");
    assert_eq!(t.log(), "deleteByCut:");

    t.eval("getSelection().collapse(ed.firstChild, 5)");
    t.send(WebInputEvent::Paste { text: Some("PT".into()), html: Some("<b onclick=x()>B</b><script>evil()</script><img onerror=alert(1) alt=i>".into()), png: None });
    assert_eq!(t.log(), "PT|<b>B</b><img alt=\"i\">|text/plain,text/html|2|insertFromPaste:PT",
        "paste delivers plain text and sanitised HTML, read-only");
    assert_eq!(t.eval("ed.innerHTML"), "world<b>B</b><img alt=\"i\">", "a rich host takes the sanitised HTML");
    assert_eq!(t.eval("[later.getData('text/plain'), later.types.length, later.items.length].join()"), ",0,0",
        "the DataTransfer is protected once dispatch ends");
    t.eval("later.setData('text/plain', 'late')");
    assert_eq!(t.eval("later.getData('text/plain')"), "", "a protected DataTransfer takes no data");

    t.eval("window.cancel = true");
    t.send(WebInputEvent::Paste { text: Some("no".into()), html: None, png: None });
    assert_eq!(t.eval("ed.textContent"), "worldB", "a canceled paste inserts nothing");
    assert_eq!(t.eval("const d = new DataTransfer(); d.setData('text', 'v'); const e = new ClipboardEvent('copy', {clipboardData: d});\
        [e.clipboardData === d, d.getData('text/plain'), d.types.join(), e instanceof Event].join()"), "true,v,text/plain,true");
}

/// A page with no clipboard (an embedding that gives it none) keeps what a cut could not copy.
#[test]
fn cut_without_a_clipboard_removes_nothing() {
    let mut page = PageSession::with_transport(Size::new(800.0, 600.0), RuntimeConfig::default(), MockTransport::default());
    page.handle_command(PageCommand::LoadHtml { base_url: SECURE.into(), html: format!("{STYLE}<input id=i value=keep><div id=ed contenteditable style='top:40px'>also kept</div>") }, &mut FixedTextMeasurer);
    let mut t = Tab { page, clip: Arc::default() };
    t.eval("i.focus(); i.select()");
    t.send(WebInputEvent::Cut);
    t.eval("ed.focus(); getSelection().selectAllChildren(ed)");
    t.send(WebInputEvent::Cut);
    assert_eq!(t.eval("[i.value, ed.textContent].join()"), "keep,also kept");
}

#[test]
fn navigator_clipboard_gesture_and_permission_gating() {
    let button = "<button id=b style='position:absolute;left:0;top:0;width:100px;height:40px'>go</button><script>window.log = [];
        const note = p => p.then(v => log.push('ok:' + v), e => log.push(e.name));</script>";
    let mut insecure = tab("http://edit.test/", button, ClipboardReadPolicy::AllowAllForTests);
    assert_eq!(insecure.eval("[typeof navigator.clipboard, typeof ClipboardItem, typeof DataTransfer].join()"), "undefined,undefined,function",
        "an insecure context has no async clipboard");

    let mut t = tab(SECURE, button, ClipboardReadPolicy::DenyAll);
    t.eval("note(navigator.clipboard.writeText('x')); note(navigator.clipboard.readText())");
    t.settle();
    assert_eq!(t.log(), "NotAllowedError|NotAllowedError", "no gesture, no clipboard");
    assert_eq!(t.clip.write_count(), 0);
    t.eval("b.onclick = () => { note(navigator.clipboard.writeText('from-click')); note(navigator.clipboard.readText()); }");
    t.click(10.0, 10.0, 1);
    t.settle();
    assert_eq!(t.log(), "ok:undefined|NotAllowedError", "a click lets the page write; DenyAll still blocks reads");
    assert_eq!(t.clip.current(), ClipboardPayload::text("from-click"));

    let mut t = tab(SECURE, button, ClipboardReadPolicy::AllowAllForTests);
    t.clip.set(ClipboardPayload { text: Some("clip-text".into()), html: Some("<i onclick=x()>h</i>".into()), png: None });
    t.eval("b.onclick = () => { note(navigator.clipboard.readText());
        navigator.clipboard.read().then(async items => { const it = items[0];
            log.push(it.types.join(), await (await it.getType('text/plain')).text(), await (await it.getType('text/html')).text()); }); }");
    t.click(10.0, 10.0, 1);
    t.settle();
    assert_eq!(t.log(), "ok:clip-text|text/plain,text/html|clip-text|<i>h</i>", "an allowed read resolves readText and read");
    t.eval("b.onclick = () => note(navigator.clipboard.write([new ClipboardItem({'text/plain': 'item', 'text/html': new Blob(['<b>i</b>'])})]))");
    t.click(10.0, 10.0, 1);
    t.settle();
    assert_eq!((t.log(), t.clip.current()), ("ok:undefined".to_string(),
        ClipboardPayload { text: Some("item".into()), html: Some("<b>i</b>".into()), png: None }), "write takes a ClipboardItem's flavours");
}

#[test]
fn edit_history_keeps_original_nodes_and_listener_identity() {
    let mut t = tab(SECURE, "<div id=ed contenteditable><span>one</span><em>two</em></div>", ClipboardReadPolicy::DenyAll);
    t.eval("ed.focus(); window.a = ed.firstChild; window.b = ed.lastChild; window.txt = a.firstChild; window.clicked = 0;
        a.addEventListener('click', () => clicked++); getSelection().collapse(txt, 3)");
    t.typed("!");
    t.typed("?");
    assert_eq!(t.eval("ed.textContent"), "one!?two");
    t.eval("document.execCommand('undo')");
    assert_eq!(t.eval("ed.textContent"), "onetwo");
    t.eval("document.execCommand('redo'); document.execCommand('selectAll'); document.execCommand('delete')");
    assert_eq!(t.eval("ed.childNodes.length"), "0");
    t.eval("document.execCommand('undo'); document.execCommand('redo'); document.execCommand('undo')");
    let node_reparsed = t.eval("[ed.firstChild !== a, ed.lastChild !== b, a.firstChild !== txt].filter(Boolean).length");
    assert_eq!(node_reparsed, "0");
    assert_eq!(t.eval("ed.firstChild.click(); [ed.textContent, clicked].join()"), "one!?two,1");
    t.eval("getSelection().setBaseAndExtent(txt, 1, txt, 3); document.execCommand('bold'); window.wrap = ed.querySelector('strong')");
    assert_eq!(t.eval("wrap.textContent"), "ne");
    t.eval("document.execCommand('undo'); document.execCommand('redo')");
    assert_eq!(t.eval("ed.querySelector('strong') === wrap && a.firstChild === txt"), "true");
}

#[test]
fn ime_preedit_owns_enter_until_commit_and_undoes_as_one_edit() {
    let mut t = tab(SECURE, "<form id=f><input id=i><button>Go</button></form>
        <script>window.log = []; window.submitted = 0; f.onsubmit = e => { e.preventDefault(); submitted++ };
        for (const k of ['compositionstart','compositionupdate','compositionend']) i.addEventListener(k, e => log.push(k + ':' + e.data));
        i.addEventListener('keydown', e => log.push(e.isComposing + ':' + e.keyCode));
        i.addEventListener('input', e => log.push(e.inputType + ':' + e.isComposing)); i.focus();</script>", ClipboardReadPolicy::DenyAll);
    t.send(WebInputEvent::CompositionStart);
    t.send(WebInputEvent::CompositionUpdate { text: "にほん".into() });
    assert_eq!(t.page.composition_preedit().unwrap().1, 0..3);
    assert_eq!(t.eval("i.value"), "にほん");
    t.key("Enter", false, false, false);
    let form_submitted_during_ime = t.eval("submitted");
    assert_eq!(form_submitted_during_ime, "0");
    assert_eq!(t.log(), "compositionstart:|compositionupdate:にほん|insertCompositionText:true|true:229");
    t.send(WebInputEvent::CompositionEnd { text: "日本".into() });
    assert!(t.page.composition_preedit().is_none());
    assert_eq!(t.eval("i.value"), "日本");
    t.key("Enter", false, false, false);
    let submitted_after_commit = t.eval("submitted");
    assert_eq!(submitted_after_commit, "1");
    assert_eq!(t.log(), "insertFromComposition:false|compositionend:日本|false:13");
    t.key("z", false, true, false);
    assert_eq!(t.eval("i.value"), "");
    t.key("z", true, true, false);
    assert_eq!(t.eval("i.value"), "日本");
}

#[test]
fn caret_tracks_graphemes_rtl_and_textarea_columns() {
    let mut t = tab(SECURE, "<div id=ed contenteditable>e\u{301}👩‍🚀א</div><textarea id=ta></textarea><input dir=rtl id=i value='אבג'>",
        ClipboardReadPolicy::DenyAll);
    t.eval("ed.focus(); getSelection().collapse(ed.firstChild, 0)");
    t.key("ArrowRight", false, false, false);
    assert_eq!(t.eval("getSelection().focusOffset"), "2");
    t.key("ArrowRight", false, false, false);
    assert_eq!(t.eval("getSelection().focusOffset"), "8");
    t.eval("getSelection().collapse(ed.firstChild, 7)");
    t.key("Backspace", false, false, false);
    assert_eq!(t.eval("ed.textContent"), "e\u{301}א");
    t.eval("i.focus(); i.setSelectionRange(1,1)");
    t.key("ArrowLeft", false, false, false);
    assert_eq!(t.eval("i.selectionStart"), "2");
    t.key("ArrowRight", false, false, false);
    assert_eq!(t.eval("i.selectionStart"), "1");
    t.eval("ta.value = 'e\\u0301👩‍🚀a\\nx\\nabc'; ta.focus(); ta.setSelectionRange(7,7)");
    t.key("ArrowDown", false, false, false);
    assert_eq!(t.eval("ta.selectionStart"), "10");
    t.key("ArrowDown", false, false, false);
    assert_eq!(t.eval("ta.selectionStart"), "13");
    t.key("ArrowUp", false, false, false);
    t.key("ArrowUp", false, false, false);
    assert_eq!(t.eval("ta.selectionStart"), "7");
    t.eval("ta.addEventListener('beforeinput', e => e.preventDefault(), {once:true})");
    t.key("Backspace", false, false, false);
    assert_eq!(t.eval("[ta.selectionStart, ta.selectionEnd].join()"), "7,7");
    t.key("Backspace", false, false, false);
    assert_eq!(t.eval("ta.selectionStart"), "2");
    assert_eq!(t.eval("document.execCommand('undo'); ta.value.slice(0,7)"), "e\u{301}👩‍🚀");
    assert_eq!(t.eval("[ta.selectionStart, ta.selectionEnd].join()"), "7,7");
}

#[test]
fn promised_clipboard_html_png_and_paste_preserve_bytes() {
    let mut t = tab(SECURE, "<div id=ed contenteditable>paste</div><script>window.log = []; ed.focus();
        ed.addEventListener('paste', async e => {
            e.preventDefault(); const d = e.clipboardData; const item = d.items[1]; const f = item.getAsFile();
            log.push(d.getData('text/html'), d.types.join(), item.type, d.files.length);
            window.pastedItem = item;
            log.push(new Uint8Array(await f.arrayBuffer()).join());
        });</script>", ClipboardReadPolicy::AllowAllForTests);
    t.key("Shift", true, false, false);
    t.eval("window.item = new ClipboardItem({'text/html':Promise.resolve('<b>日本</b>'),
        'image/png':Promise.resolve(new Blob([new Uint8Array([137,80,78,71,0,255,1])],{type:'image/png'}))});
        navigator.clipboard.write([item]).then(() => log.push('ok'), e => log.push(e.name))");
    t.settle();
    assert_eq!(t.log(), "ok");
    let payload = t.clip.current();
    assert_eq!(payload.html.as_deref(), Some("<b>日本</b>"));
    assert_eq!(payload.png.as_deref(), Some(&[137, 80, 78, 71, 0, 255, 1][..]));
    t.eval("navigator.clipboard.read().then(async ([it]) => {
        log.push(await (await it.getType('text/html')).text(), new Uint8Array(await (await it.getType('image/png')).arrayBuffer()).join());
    })");
    t.settle();
    assert_eq!(t.log(), "<b>日本</b>|137,80,78,71,0,255,1");
    t.send(WebInputEvent::KeyDown { key: "v".into(), code: "KeyV".into(), shift: false, ctrl: false, alt: false, meta: true });
    t.send(WebInputEvent::Paste { text: Some(String::new()), html: None, png: None });
    t.settle();
    assert_eq!(t.log(), "<b>日本</b>|text/html,Files|image/png|1|137,80,78,71,0,255,1");
    assert_eq!(t.eval("pastedItem.getAsFile() === null"), "true", "the retained item is protected after dispatch");
    assert_eq!(t.eval("ed.textContent"), "paste");
    t.eval("navigator.clipboard.write([new ClipboardItem({'image/png':Promise.reject('failed')})]).catch(e => log.push(e))");
    t.settle();
    assert_eq!(t.log(), "failed");
    assert_eq!(t.clip.write_count(), 1);
}

#[test]
fn drag_transfer_is_protected_until_accepted_drop() {
    let mut t = tab(SECURE, "<div id=source draggable=true style='height:50px'>one</div><div id=dest style='height:50px'>two</div>
        <script>window.log = [];
        source.addEventListener('dragstart', e => { log.push(e.type); e.dataTransfer.setData('text/plain','payload'); });
        dest.addEventListener('dragover', e => { log.push(e.type, e.dataTransfer.types.join(), e.dataTransfer.getData('text')); e.preventDefault(); });
        dest.addEventListener('drop', e => { log.push(e.type, e.dataTransfer.getData('text')); window.saved = e.dataTransfer; e.preventDefault(); });
        source.addEventListener('dragend', e => log.push(e.type));</script>", ClipboardReadPolicy::DenyAll);
    t.send(WebInputEvent::MouseDown { x: 8., y: 10., button: 0, clicks: 1 });
    t.send(WebInputEvent::MouseMove { x: 8., y: 60. });
    t.send(WebInputEvent::MouseUp { x: 8., y: 60., button: 0 });
    assert_eq!(t.log(), "dragstart|dragover|text/plain||drop|payload|dragend");
    assert_eq!(t.eval("saved.getData('text')"), "");
}
