//! Browser chrome and CEF page colours follow the active system theme.

use makepad_widgets::*;

/// System theme colours used by the browser chrome and generated pages.
#[derive(Clone, Debug)]
pub struct Palette {
    /// Tab strip background (the "frame").
    pub darker_background: String,
    /// Active tab + toolbar.
    pub background: String,
    pub foreground: String,
    pub dark_foreground: String,
    pub bright_foreground: String,
    pub muted: String,
    pub accent: String,
}

impl Palette {
    /// Read the owning VM after the system stylesheet is installed.
    pub fn for_vm(vm: &mut ScriptVm) -> Self {
        let mut hex = |role| {
            let color = theme_tokens::color(vm, role)
                .unwrap_or_else(|| panic!("missing system theme colour: {role}"));
            format!("#{:08x}", color.to_u32())
        };
        Self {
            darker_background: hex("color_bg_container"),
            background: hex("color_bg_app"),
            foreground: hex("color_text"),
            dark_foreground: hex("color_text_disabled"),
            bright_foreground: hex("color_text_hover"),
            muted: hex("color_bevel_outset_2"),
            accent: hex("color_focus"),
        }
    }

    /// Bind the browser's Splash roles directly to the installed theme.
    pub fn splash_source(&self) -> String {
        String::from("mod.browser_theme = {\n\
            darker_background: mod.theme.color_bg_container\n\
            background: mod.theme.color_bg_app\n\
            dark_background: mod.theme.color_bg_container\n\
            lighter_background: mod.theme.color_fg_app\n\
            foreground: mod.theme.color_text\n\
            dark_foreground: mod.theme.color_text_disabled\n\
            bright_foreground: mod.theme.color_text_hover\n\
            muted: mod.theme.color_bevel_outset_2\n\
            selection: mod.theme.color_bg_highlight\n\
            accent: mod.theme.color_focus\n\
            }\ntrue\n")
    }

    /// Evaluate `mod.browser_theme` into the VM. Call after
    /// `makepad_widgets::script_mod(vm)` and before the chrome modules.
    pub fn apply(&self, vm: &mut ScriptVm) {
        let script_mod_id = ScriptMod::new(env!("CARGO_MANIFEST_DIR"), "browser_theme", "browser_theme.splash", 0, 0, &self.splash_source(), &[]);
        vm.eval(script_mod_id);
        for e in vm.take_errors() {
            log!("browser theme: {}", e);
        }
    }

    /// What CEF fills the page with before the site has composited anything,
    /// and behind area a reflow has not reached yet. The same colour as the
    /// ground the page quad sits on, so neither a cold tab nor a mid-resize
    /// page shows a black hole.
    pub fn page_background_argb(&self) -> u32 {
        parse_argb(&self.darker_background).expect("a system theme colour")
    }

    pub fn is_dark(&self) -> bool {
        let c = parse_hex(&self.background).expect("a system theme colour");
        0.2126 * c.x + 0.7152 * c.y + 0.0722 * c.z < 0.5
    }

    /// The new-tab page: a data URL in the theme's colours, so a fresh tab
    /// never flashes white.
    pub fn new_tab_url(&self) -> String {
        let html = format!(
            "<!doctype html><html><head><meta charset=utf-8><title>New Tab</title>\
             <style>html,body{{margin:0;height:100%;background:{bg};color:{fg};\
             font:14px -apple-system,Helvetica,Arial,sans-serif}}\
             .c{{display:flex;height:100%;align-items:center;justify-content:center;\
             flex-direction:column;gap:10px}}.n{{font-size:28px;letter-spacing:1px;color:{fgb}}}\
             .s{{color:{fgd}}}</style></head><body><div class=c>\
             <div class=n>browser</div><div class=s>Type a URL or search in the box above</div>\
             </div></body></html>",
            bg = self.darker_background,
            fg = self.foreground,
            fgb = self.bright_foreground,
            fgd = self.dark_foreground,
        );
        format!("data:text/html;charset=utf-8,{}", percent_encode(&html))
    }
}

/// How the welcome page's address begins, for [`is_native_welcome_url`].
const WELCOME_PREFIX: &str = "data:text/html;charset=utf-8,%3C%21doctype%20html%3E%3Chtml%20data-welcome";

/// The start page of the native engine, in the theme's colours. It is also its
/// test page: flex boxes, a gradient, type, a picture, inline SVG and a form.
pub fn native_welcome_url(palette: &Palette) -> String {
    const PICTURE: &str = "<svg xmlns='http://www.w3.org/2000/svg' width='96' height='96' viewBox='0 0 96 96'>\
        <rect width='96' height='96' rx='18' fill='#3b6ea8'/><circle cx='66' cy='30' r='13' fill='#ffd166'/>\
        <path d='M12 80 L38 42 L56 66 L68 54 L84 80 Z' fill='#1d3557'/></svg>";
    const INTERACTIVE: &str = r#"<section id="playground">
        <h2>Tasks <span id="task-count">0</span></h2>
        <form id="task-form"><input id="task-name" type="text" placeholder="New task">
        <button type="submit">Add task</button></form><ul id="tasks"></ul>
        <button id="animate" type="button">Toggle rAF animation</button>
        <button id="promise" type="button">Log Promise</button>
        <div class="track"><div id="bar"></div></div></section>
        <script>
        const byId = id => document.getElementById(id);
        const list = byId('tasks'), nameField = byId('task-name');
        function updateCount() { byId('task-count').textContent = String(list.children.length); }
        byId('task-form').onsubmit = e => {
            e.preventDefault();
            let text = nameField.value.trim();
            if (!text) return;
            let item = document.createElement('li'), remove = document.createElement('button');
            item.classList.add('task'); item.textContent = text + ' ';
            remove.textContent = 'Remove'; remove.onclick = () => { item.remove(); updateCount(); };
            item.appendChild(remove); list.appendChild(item); nameField.value = ''; updateCount();
        };
        let frame = null;
        function animate(t) {
            byId('bar').style.width = (10 + (1 + Math.sin(t / 500)) * 45) + '%';
            frame = requestAnimationFrame(animate);
        }
        byId('animate').onclick = () => {
            if (frame === null) frame = requestAnimationFrame(animate);
            else { cancelAnimationFrame(frame); frame = null; }
        };
        byId('promise').onclick = () => {
            console.log('Promise queued');
            Promise.resolve('Promise resolved').then(value => console.log(value));
        };
        console.log('Welcome page ready');
        </script>"#;
    let html = format!(
        "<!doctype html><html data-welcome><head><meta charset=utf-8><title>Makepad Browser</title><style>\
         body{{margin:0;background:{bg};color:{fg};font-family:sans-serif;font-size:14px;line-height:1.5}}\
         header{{display:flex;align-items:center;gap:20px;padding:28px 32px;\
         background:linear-gradient(120deg,{accent},{frame} 70%)}}\
         h1{{margin:0;font-size:30px;color:{bright}}}header p{{margin:4px 0 0;color:{bright}}}\
         main{{padding:24px 32px}}h2{{font-size:17px;color:{bright};margin:0 0 6px}}\
         .cards{{display:flex;flex-wrap:wrap;gap:16px;margin-bottom:24px}}\
         .card{{flex:1 1 200px;padding:16px 18px;background:{panel};border:1px solid {muted};border-radius:10px}}\
         .card p{{margin:0 0 8px}}.card p::before{{content:\"\\2022  \"}}\
         a{{color:{bright};text-decoration:underline}}a:hover{{background:{muted}}}\
         form{{display:flex;flex-wrap:wrap;align-items:center;gap:10px;margin:14px 0}}\
         input,select,button{{font-size:14px}}input[type=text]{{width:280px}}\
         .track{{width:200px;height:5px;margin:12px 0 20px;background:{panel}}}#bar{{width:10%;height:5px;background:{accent}}}.task{{margin:6px 0}}\
         label{{display:flex;align-items:center;gap:6px}}\
         </style></head><body>\
         <header><img width=72 height=72 alt=picture src=\"data:image/svg+xml,{picture}\">\
         <div><h1>Makepad Browser</h1><p>HTML and CSS, parsed, styled, laid out and painted in Rust.</p></div></header>\
         <main><div class=cards>\
         <div class=card><h2>Layout</h2><p>Block, inline and flex boxes.</p><a href=\"https://example.com/\">example.com</a></div>\
         <div class=card><h2>Vector</h2>\
         <svg width=120 height=48 viewBox=\"0 0 60 24\"><rect x=1 y=1 width=58 height=22 rx=6 fill=\"#3b6ea8\"></rect>\
         <circle cx=14 cy=12 r=7 fill=\"#ffd166\"></circle><path d=\"M28 18 L38 6 L48 18 Z\" fill=\"#ffffff\"></path></svg>\
         <p>Inline SVG with a view box.</p></div>\
         <div class=card><h2>Pages</h2><p>Links, history and fragments.</p><a href=\"#form\">to the form</a> \
         &middot; <a href=\"https://makepad.nl/\">makepad.nl</a></div></div>\
         {interactive}<h2 id=form>Open a page</h2>\
         <form action=\"https://www.google.com/search\">\
         <input type=text name=q placeholder=\"Search the web\">\
         <label><input type=checkbox checked> checkbox</label>\
         <label><input type=radio name=r checked> radio</label>\
         <select><option>select</option><option>second</option></select>\
         <button type=submit>Search</button></form>\
         </main></body></html>",
        bg = palette.background,
        frame = palette.darker_background,
        panel = palette.darker_background,
        fg = palette.foreground,
        bright = palette.bright_foreground,
        muted = palette.muted,
        accent = palette.accent,
        interactive = INTERACTIVE,
        picture = percent_encode(PICTURE),
    );
    format!("data:text/html;charset=utf-8,{}", percent_encode(&html))
}

/// Is this the native engine's start page (never shown in the omnibox)?
pub fn is_native_welcome_url(url: &str) -> bool {
    url.starts_with(WELCOME_PREFIX)
}

pub fn parse_hex(s: &str) -> Option<Vec4f> {
    let s = s.trim().trim_start_matches('#');
    let rgba = match s.len() {
        6 => (u32::from_str_radix(s, 16).ok()? << 8) | 0xff,
        8 => u32::from_str_radix(s, 16).ok()?,
        _ => return None,
    };
    Some(Vec4f::from_u32(rgba))
}

/// A theme role as opaque ARGB (`0xFFRRGGBB`) for CEF's page background.
pub fn parse_argb(s: &str) -> Option<u32> {
    Some(0xff00_0000 | (parse_hex(s)?.to_u32() >> 8))
}

/// Minimal percent-encoding for a `data:` URL payload.
pub fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

/// Is this new-tab-page URL (never shown in the omnibox)?
pub fn is_new_tab_url(url: &str) -> bool {
    url.starts_with("data:text/html;charset=utf-8,%3C%21doctype%20html%3E%3Chtml%3E%3Chead%3E%3Cmeta%20charset%3Dutf-8%3E%3Ctitle%3ENew%20Tab")
        || url == "about:blank"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_tab_url_is_recognised() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(makepad_widgets::script_mod);
        let p = cx.with_vm(Palette::for_vm);
        assert!(is_new_tab_url(&p.new_tab_url()));
        assert!(is_native_welcome_url(&native_welcome_url(&p)));
        assert!(!is_native_welcome_url(&p.new_tab_url()) && !is_new_tab_url(&native_welcome_url(&p)));
        assert!(!is_new_tab_url("https://makepad.nl"));
    }

    #[test]
    fn welcome_controls_and_console_mount() {
        use makepad_web_renderer::wt::{FixedTextMeasurer,PageCommand,PageEvent,Size};
        use makepad_web_runtime::{PageSession,RuntimeConfig,RuntimeEvent};
        use std::time::Duration;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        let mut app = cx.with_vm(|vm| crate::App::from_script_mod(vm,<crate::App as AppMain>::script_mod));
        let panel = app.ui.widget(&cx,ids!(console_panel));
        assert!(!panel.visible());
        app.toggle_console(&mut cx);
        assert!(panel.visible());
        assert!(app.ui.widget(&cx,ids!(console_log)).borrow::<crate::chrome::ConsoleLogView>().is_some());
        assert!(app.ui.widget(&cx,ids!(console_input)).borrow::<TextInput>().is_some());
        let url = native_welcome_url(&crate::palette());
        let mut p = PageSession::new(Size::new(900.0,700.0),RuntimeConfig::default());
        p.handle_command(PageCommand::Navigate { url },&mut FixedTextMeasurer);
        let mut events = p.poll_until_idle(&mut FixedTextMeasurer,Duration::from_secs(2));
        assert!(!p.has_pending_raf() && p.next_wakeup().is_none());
        let source = r#"byId('task-name').value='read';
            let prevented=!byId('task-form').dispatchEvent(new Event('submit',{cancelable:true}));
            let counts=[byId('task-count').textContent];
            list.querySelector('button').dispatchEvent(new Event('click')); counts.push(byId('task-count').textContent);
            byId('promise').dispatchEvent(new Event('click')); byId('animate').dispatchEvent(new Event('click'));
            [prevented,counts.join()].join('|')"#;
        events.extend(p.handle_command(PageCommand::EvalJs {id:1,source:source.into()},&mut FixedTextMeasurer));
        assert!(events.iter().any(|e|matches!(e,RuntimeEvent::Page(PageEvent::EvalResult {ok:true,value,..}) if value=="true|1,0")), "{events:?}");
        assert!(events.iter().any(|e|matches!(e,RuntimeEvent::Page(PageEvent::Console {message,..}) if message=="Promise resolved")));
        assert!(p.has_pending_raf());
        p.advance_time(Duration::from_millis(16),true,&mut FixedTextMeasurer);
        p.handle_command(PageCommand::EvalJs {id:2,source:"byId('animate').onclick()".into()},&mut FixedTextMeasurer);
        assert!(!p.has_pending_raf());
        assert_eq!(p.stats().js_errors,0);
    }

    #[test]
    fn hex_parses() {
        let c = parse_hex("#8ab4f8").unwrap();
        assert!((c.x - 0x8a as f32 / 255.0).abs() < 1e-6);
        assert!(parse_hex("#12345").is_none());
    }

    #[test]
    fn argb_is_opaque() {
        // CEF paints the page on this before the site composites; a
        // transparent (or zero) colour is what makes a page open black.
        assert_eq!(parse_argb("#202124"), Some(0xff20_2124));
        assert_eq!(parse_argb("202124"), Some(0xff20_2124));
        assert_eq!(parse_argb("#nope"), None);
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(makepad_widgets::script_mod);
        cx.with_vm(|vm| {
            let p = Palette::for_vm(vm);
            let ground = theme_tokens::color(vm, "color_bg_container").unwrap();
            assert_eq!(p.page_background_argb(), 0xff00_0000 | (ground.to_u32() >> 8),
                "the CEF fill must match the themed ground the page sits on");
        });
    }
}
