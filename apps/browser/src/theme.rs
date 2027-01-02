#![forbid(unsafe_code)]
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
    pub bright_foreground: String,
    pub muted: String,
    pub accent: String,
    /// The system sheet's own title bar behind the tabs, focused and not, where
    /// it is a dark band over light windows (Windows 2000's blue). Elsewhere
    /// the tabs sit on Chrome's frame.
    pub title_bar: Option<[u32; 2]>,
}

impl Palette {
    /// Read the owning VM after the system stylesheet is installed.
    pub fn for_vm(vm: &mut ScriptVm) -> Self {
        let mut hex = |role| {
            let color = theme_tokens::color(vm, role)
                .unwrap_or_else(|| panic!("missing system theme colour: {role}"));
            format!("#{:08x}", color.to_u32())
        };
        let mut palette = Self {
            darker_background: hex("color_bg_container"),
            background: hex("color_bg_app"),
            foreground: hex("color_text"),
            bright_foreground: hex("color_text_hover"),
            muted: hex("color_bevel_outset_2"),
            accent: hex("color_focus"),
            title_bar: None,
        };
        let look = desktop_style::caption_look(vm);
        if !palette.is_dark() && is_dark(Vec4f::from_u32(look.bar)) {
            palette.title_bar = Some([look.bar, look.bar_unfocused]);
        }
        palette
    }

    /// Bind the browser's Chrome Refresh 2023+ Splash palette tokens, following
    /// the active system theme's light/dark polarity.
    pub fn splash_source(&self) -> String {
        let mut source = self.chrome_tokens();
        if let Some([frame, inactive]) = self.title_bar {
            // Tabs behind the active one stand on the window's face, so their
            // titles read the same along the whole gradient.
            source.push_str(&format!("mod.browser_theme.frame = #x{frame:08x}\n\
                mod.browser_theme.frame_inactive = #x{inactive:08x}\n\
                mod.browser_theme.tab_ground = #x{}\n", self.background.trim_start_matches('#')));
        }
        source.push_str("true\n");
        source
    }

    fn chrome_tokens(&self) -> String {
        if self.is_dark() {
            String::from(
                "mod.browser_theme = {\n\
                frame: #x202124ff\n\
                frame_inactive: #x292a2dff\n\
                toolbar: #x35363aff\n\
                toolbar_border: #x47494eff\n\
                tab_ground: #x00000000\n\
                tab_hover: #x2d2f34ff\n\
                tab_sep: #x5f636899\n\
                tab_text: #xe8eaedff\n\
                tab_text_inactive: #x9aa0a6ff\n\
                tab_icon_inactive: #x9aa0a6ff\n\
                tab_btn_hover: #xffffff20\n\
                toolbar_icon: #xe8eaedff\n\
                toolbar_icon_muted: #x9aa0a6ff\n\
                toolbar_icon_disabled: #x686c72ff\n\
                btn_hover: #xffffff1a\n\
                btn_down: #xffffff28\n\
                omnibox_bg: #x202124ff\n\
                omnibox_bg_hover: #x292a2dff\n\
                omnibox_bg_focus: #x202124ff\n\
                omnibox_ring: #x8ab4f8ff\n\
                omnibox_chip_bg: #x35363aff\n\
                omnibox_chip_bg_focus: #x35363aff\n\
                omnibox_chip_hover: #x47494eff\n\
                omnibox_text: #xe8eaedff\n\
                omnibox_placeholder: #x9aa0a6ff\n\
                omnibox_warning: #xfdd663ff\n\
                omnibox_cursor: #x8ab4f8ff\n\
                omnibox_selection: #x8ab4f844\n\
                menu_bg: #x292a2dff\n\
                menu_border: #x494b50ff\n\
                menu_shadow: #x00000066\n\
                menu_hover: #xffffff14\n\
                menu_down: #xffffff22\n\
                menu_divider: #xffffff1c\n\
                status_bg: #x292a2dff\n\
                status_border: #x3c4043ff\n\
                dt_tag: #xff9da4ff dt_attr: #x93c5fdff dt_value: #xa8db9cff\n\
                dt_toolbar_bg: #x292a2dff dt_surface_subtle: #x242528ff dt_card_bg: #x292a2dff\n\
                dt_hairline: #x3c4043ff dt_row_line: #xffffff12 dt_indent_guide: #xffffff17\n\
                dt_input_bg: #x1b1c1eff dt_input_border: #x46494eff dt_input_border_hover: #x5f6368ff\n\
                dt_pill_active: #x8ab4f830 dt_pill_active_hover: #x8ab4f845 dt_badge_bg: #xffffff17\n\
                dt_row_hover: #xffffff0d dt_row_selected: #x8ab4f826 dt_tab_active: #xffffff0c\n\
                dt_accent: #x8ab4f8ff dt_accent_text: #xa8c7faff dt_punct: #x9aa0a6ff dt_prop: #x78d9ecff\n\
                dt_danger: #xf28b82ff dt_danger_hover: #xf28b8229\n\
                dt_warn: #xfdd663ff dt_warn_bg: #xfdd6631a dt_error: #xf28b82ff dt_error_bg: #xf28b821e\n\
                dt_ok: #x81c995ff dt_ok_bg: #x81c99526 dt_info: #x8ab4f8ff dt_info_bg: #x8ab4f826\n\
                dt_box_margin: #x5e4329ff dt_box_border: #x5f5226ff dt_box_padding: #x3b5232ff\n\
                dt_box_content: #x2c4a66ff dt_box_line: #xffffff38 dt_box_text: #xe8eaedff\n\
                console_bg: #x202124ff\n\
                console_header: #x292a2dff\n\
                console_input_bg: #x292a2dff\n\
                console_input_border: #x494b50ff\n\
                }\n",
            )
        } else {
            String::from(
                "mod.browser_theme = {\n\
                frame: #xdee1e6ff\n\
                frame_inactive: #xe8eaedff\n\
                toolbar: #xffffffff\n\
                toolbar_border: #xdadce0ff\n\
                tab_ground: #x00000000\n\
                tab_hover: #xcfd5ddff\n\
                tab_sep: #x5f636866\n\
                tab_text: #x202124ff\n\
                tab_text_inactive: #x444746ff\n\
                tab_icon_inactive: #x5f6368ff\n\
                tab_btn_hover: #x00000014\n\
                toolbar_icon: #x3c4043ff\n\
                toolbar_icon_muted: #x5f6368ff\n\
                toolbar_icon_disabled: #xadb1b6ff\n\
                btn_hover: #x00000010\n\
                btn_down: #x0000001c\n\
                omnibox_bg: #xf1f3f4ff\n\
                omnibox_bg_hover: #xe8eaedff\n\
                omnibox_bg_focus: #xffffffff\n\
                omnibox_ring: #x1a73e8ff\n\
                omnibox_chip_bg: #xffffffff\n\
                omnibox_chip_bg_focus: #xf1f3f4ff\n\
                omnibox_chip_hover: #xe2e5e9ff\n\
                omnibox_text: #x202124ff\n\
                omnibox_placeholder: #x5f6368ff\n\
                omnibox_warning: #x8a5000ff\n\
                omnibox_cursor: #x1a73e8ff\n\
                omnibox_selection: #x1a73e833\n\
                menu_bg: #xffffffff\n\
                menu_border: #xdadce0ff\n\
                menu_shadow: #x00000028\n\
                menu_hover: #x0000000d\n\
                menu_down: #x00000018\n\
                menu_divider: #xe8eaedff\n\
                status_bg: #xf8f9faff\n\
                status_border: #xdadce0ff\n\
                dt_tag: #x8c1648ff dt_attr: #x114792ff dt_value: #x237238ff\n\
                dt_toolbar_bg: #xf1f3f4ff dt_surface_subtle: #xf8f9faff dt_card_bg: #xffffffff\n\
                dt_hairline: #xdadce0ff dt_row_line: #x00000012 dt_indent_guide: #x00000017\n\
                dt_input_bg: #xffffffff dt_input_border: #xc4c7cbff dt_input_border_hover: #x9aa0a6ff\n\
                dt_pill_active: #x1a73e81f dt_pill_active_hover: #x1a73e830 dt_badge_bg: #x0000000f\n\
                dt_row_hover: #x0000000a dt_row_selected: #x1a73e81c dt_tab_active: #x00000009\n\
                dt_accent: #x1a73e8ff dt_accent_text: #x0b57d0ff dt_punct: #x5f6368ff dt_prop: #xb3261eff\n\
                dt_danger: #xc5221fff dt_danger_hover: #xd930251a\n\
                dt_warn: #x8a5000ff dt_warn_bg: #xfef7e0ff dt_error: #xc5221fff dt_error_bg: #xfce8e6ff\n\
                dt_ok: #x137333ff dt_ok_bg: #xe6f4eaff dt_info: #x1a73e8ff dt_info_bg: #xe8f0feff\n\
                dt_box_margin: #xf9cc9dff dt_box_border: #xfde9a8ff dt_box_padding: #xc3d9a5ff\n\
                dt_box_content: #xa9cbe8ff dt_box_line: #x00000033 dt_box_text: #x202124ff\n\
                console_bg: #xffffffff\n\
                console_header: #xf1f3f4ff\n\
                console_input_bg: #xf1f3f4ff\n\
                console_input_border: #xdadce0ff\n\
                }\n",
            )
        }
    }

    pub fn chrome_icon_on(&self) -> Vec4f {
        if self.is_dark() {
            parse_hex("#e8eaed").unwrap()
        } else {
            parse_hex("#3c4043").unwrap()
        }
    }

    pub fn chrome_icon_off(&self) -> Vec4f {
        if self.is_dark() {
            parse_hex("#686c72").unwrap()
        } else {
            parse_hex("#adb1b6").unwrap()
        }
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
        is_dark(parse_hex(&self.background).expect("a system theme colour"))
    }

    /// The new-tab page: a data URL in the Chrome theme's colours, so a fresh tab
    /// never flashes white and stays crisp in both dark and light modes.
    pub fn new_tab_url(&self) -> String {
        let (bg, fg, fgb, fgd) = if self.is_dark() {
            ("#202124", "#e8eaed", "#e8eaed", "#9aa0a6")
        } else {
            ("#ffffff", "#202124", "#202124", "#5f6368")
        };
        let html = format!(
            "<!doctype html><html><head><meta charset=utf-8><title>New Tab</title>\
             <style>html,body{{margin:0;height:100%;background:{bg};color:{fg};\
             font:14px -apple-system,Helvetica,Arial,sans-serif}}\
             .c{{display:flex;height:100%;align-items:center;justify-content:center;\
             flex-direction:column;gap:10px}}.n{{font-size:28px;letter-spacing:1px;color:{fgb}}}\
             .s{{color:{fgd}}}</style></head><body><div class=c>\
             <div class=n>browser</div><div class=s>Type a URL or search in the box above</div>\
             </div></body></html>",
        );
        format!("data:text/html;charset=utf-8,{}", percent_encode(&html))
    }
}

fn is_dark(c: Vec4f) -> bool {
    0.2126 * c.x + 0.7152 * c.y + 0.0722 * c.z < 0.5
}

/// The welcome page's name, also its tab's before the page has said it.
pub const WELCOME_TITLE: &str = "Makepad Browser";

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
        "<!doctype html><html data-welcome><head><meta charset=utf-8><title>{WELCOME_TITLE}</title><style>\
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

/// Address shown in the omnibox (built-in start/new-tab URLs stay hidden).
pub fn shown_url_for(url: &str) -> String {
    if is_new_tab_url(url) || is_native_welcome_url(url) {
        String::new()
    } else {
        url.to_string()
    }
}

/// Is this the native engine's start page (never shown in the omnibox)?
pub fn is_native_welcome_url(url: &str) -> bool {
    url.starts_with(WELCOME_PREFIX)
}

/// The "About browser" info page as a themed `data:` URL.
pub fn about_page_url(palette: &Palette, native: bool) -> String {
    let engine = if native {
        "pages parsed, styled, laid out and painted by the native Rust engine."
    } else {
        "pages rendered by Chromium in the browser host, shown as shared GPU textures."
    };
    let html = format!(
        "<!doctype html><title>About browser</title><body style=\"background:{bg};color:{fg};font:14px -apple-system,Helvetica,sans-serif;padding:32px\">\
         <h2 style=\"font-weight:500\">browser</h2>\
         <p>Makepad chrome; {engine}</p></body>",
        bg = palette.darker_background,
        fg = palette.foreground,
    );
    format!("data:text/html;charset=utf-8,{}", percent_encode(&html))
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
        assert!(app.ui.widget(&cx,ids!(console_panel)).is_empty());
        app.toggle_console(&mut cx);
        let panel = app.ui.widget(&cx,ids!(console_panel));
        assert!(!panel.is_empty() && panel.visible());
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
    fn dark_and_light_chrome_palettes_apply_cleanly() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        cx.with_vm(|vm| {
            crate::makepad_widgets::script_mod(vm);
            let _ = vm.take_errors();
            let dark = Palette {
                darker_background: "#202124ff".into(),
                background: "#35363aff".into(),
                foreground: "#e8eaedff".into(),
                bright_foreground: "#ffffffff".into(),
                muted: "#5f6368ff".into(),
                accent: "#8ab4f8ff".into(),
                title_bar: None,
            };
            let light = Palette {
                darker_background: "#dee1e6ff".into(),
                background: "#ffffffff".into(),
                foreground: "#202124ff".into(),
                bright_foreground: "#000000ff".into(),
                muted: "#dadce0ff".into(),
                accent: "#1a73e8ff".into(),
                title_bar: None,
            };
            assert!(dark.is_dark() && !light.is_dark());
            assert!(is_new_tab_url(&dark.new_tab_url()));
            assert!(is_new_tab_url(&light.new_tab_url()));
            assert_ne!(dark.chrome_icon_on(), light.chrome_icon_on());
            assert_ne!(dark.chrome_icon_off(), light.chrome_icon_off());

            makepad_file_preview::script_mod(vm);
            for (label, pal) in [("dark", &dark), ("light", &light)] {
                let src = pal.splash_source();
                let mod_id = ScriptMod::new(env!("CARGO_MANIFEST_DIR"), "browser_theme_test", "browser_theme_test.splash", 0, 0, &src, &[]);
                vm.eval(mod_id);
                let errs = vm.take_errors();
                assert!(errs.is_empty(), "{label} browser_theme splash errors: {errs:?}");
                // Every chrome module, in the app's order (each builds on the ones before it).
                let modules: [(&str, fn(&mut ScriptVm) -> ScriptValue); 18] = [
                    ("loading", crate::loading::script_mod),
                    ("theme controls", crate::theme::script_mod),
                    ("console", crate::console::script_mod),
                    ("styles", crate::devtools_styles::script_mod),
                    ("elements", crate::devtools_dom::script_mod),
                    ("network", crate::devtools_network::script_mod),
                    ("application", crate::devtools_application::script_mod),
                    ("performance", crate::devtools_perf::script_mod),
                    ("sources", crate::devtools_sources::script_mod),
                    ("devtools", crate::devtools::script_mod),
                    ("tab_strip", crate::tab_strip::script_mod),
                    ("media_ui", crate::media_ui::script_mod),
                    ("bookmarks", crate::bookmarks::script_mod),
                    ("downloads", crate::downloads::script_mod),
                    ("chrome", crate::chrome::script_mod),
                    ("find_bar", crate::find_bar::script_mod),
                    ("site_perms_ui", crate::site_perms_ui::script_mod),
                    ("settings_page", crate::settings_page::script_mod),
                ];
                for (name, module) in modules {
                    module(vm);
                    let errs = vm.take_errors();
                    assert!(errs.is_empty(), "{label} {name}::script_mod errors: {errs:?}");
                }
            }
        });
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

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*
    // DevTools controls own every state colour, so the system theme's focus
    // and hover faces never leak in. Corner radii are Sdf2d radii (drawn 2x).
    mod.widgets.DtButton = ButtonFlatter{
        height: 22 margin: 0 padding: Inset{left: 7 right: 7}
        align: Align{x: 0.5 y: 0.5}
        draw_text +: {
            color: mod.browser_theme.tab_text color_hover: mod.browser_theme.tab_text
            color_down: mod.browser_theme.tab_text color_focus: mod.browser_theme.tab_text
            text_style: theme.font_regular{font_size: 9.5}
        }
        draw_bg +: {
            color: #0000 color_hover: mod.browser_theme.btn_hover color_down: mod.browser_theme.btn_down
            color_focus: #0000 border_size: 0.0 border_radius: 2.5
        }
    }
    // Filter and sub-tab pills: muted at rest, an accent-tinted pill when on.
    // `devtools::mark_button` switches between the two looks.
    mod.widgets.DtPill = mod.widgets.DtButton{
        height: 20 padding: Inset{left: 9 right: 9}
        draw_text +: {color: mod.browser_theme.tab_text_inactive color_focus: mod.browser_theme.tab_text_inactive}
        draw_bg +: {border_radius: 5.0}
    }
    mod.widgets.DtPillOn = mod.widgets.DtPill{
        draw_text +: {
            color: mod.browser_theme.dt_accent_text color_hover: mod.browser_theme.dt_accent_text
            color_down: mod.browser_theme.dt_accent_text color_focus: mod.browser_theme.dt_accent_text
        }
        draw_bg +: {
            color: mod.browser_theme.dt_pill_active color_hover: mod.browser_theme.dt_pill_active_hover
            color_down: mod.browser_theme.dt_pill_active_hover color_focus: mod.browser_theme.dt_pill_active
        }
    }
    mod.widgets.DtDangerButton = mod.widgets.DtButton{
        draw_text +: {
            color: mod.browser_theme.dt_danger color_hover: mod.browser_theme.dt_danger
            color_down: mod.browser_theme.dt_danger color_focus: mod.browser_theme.dt_danger
        }
        draw_bg +: {color_hover: mod.browser_theme.dt_danger_hover color_down: mod.browser_theme.dt_danger_hover}
    }
    mod.widgets.DtCode = Label{
        width: Fill draw_text +: {color: mod.browser_theme.tab_text text_style: theme.font_code{font_size: 9}}
    }
    mod.widgets.DtMuted = mod.widgets.DtCode{draw_text +: {color: mod.browser_theme.tab_text_inactive}}
    mod.widgets.DtField = TextInputFlat{
        width: Fill height: 22 margin: 0 padding: Inset{left: 8 right: 8 top: 3 bottom: 3}
        draw_text +: {
            color: mod.browser_theme.omnibox_text color_hover: mod.browser_theme.omnibox_text
            color_focus: mod.browser_theme.omnibox_text color_down: mod.browser_theme.omnibox_text
            color_empty: mod.browser_theme.omnibox_placeholder color_empty_hover: mod.browser_theme.omnibox_placeholder
            color_empty_focus: mod.browser_theme.omnibox_placeholder
            text_style: theme.font_code{font_size: 9}
        }
        draw_bg +: {
            border_radius: 2.5 border_size: 1.0
            color: mod.browser_theme.dt_input_bg color_hover: mod.browser_theme.dt_input_bg
            color_focus: mod.browser_theme.dt_input_bg color_down: mod.browser_theme.dt_input_bg
            color_empty: mod.browser_theme.dt_input_bg
            border_color: mod.browser_theme.dt_input_border border_color_empty: mod.browser_theme.dt_input_border
            border_color_hover: mod.browser_theme.dt_input_border_hover
            border_color_focus: mod.browser_theme.omnibox_ring border_color_down: mod.browser_theme.omnibox_ring
        }
        draw_cursor +: {color: mod.browser_theme.omnibox_cursor}
        draw_selection +: {
            color: mod.browser_theme.omnibox_selection color_hover: mod.browser_theme.omnibox_selection
            color_focus: mod.browser_theme.omnibox_selection color_down: mod.browser_theme.omnibox_selection
            color_empty: mod.browser_theme.omnibox_selection
        }
    }
    // A pane toolbar: a calm surface with a 1px hairline along its bottom.
    mod.widgets.DtBar = SolidView{
        width: Fill height: 30 flow: Right align: Align{y: 0.5} spacing: 3
        padding: Inset{left: 6 right: 6 bottom: 1}
        draw_bg +: {
            color: mod.browser_theme.dt_surface_subtle
            line: uniform(mod.browser_theme.dt_hairline)
            pixel: fn() {
                if self.pos.y * self.rect_size.y >= self.rect_size.y - 1.0 {return Pal.premul(self.line)}
                return Pal.premul(self.color)
            }
        }
    }
    mod.widgets.DtVDivider = SolidView{
        width: 1 height: 16 margin: Inset{left: 4 right: 4} draw_bg +: {color: mod.browser_theme.dt_hairline}
    }
    mod.widgets.DtHairline = SolidView{width: Fill height: 1 draw_bg +: {color: mod.browser_theme.dt_hairline}}
    // A segmented control well; DtPill children sit inside it.
    mod.widgets.DtSegment = RoundedView{
        width: Fit height: 24 flow: Right align: Align{y: 0.5} spacing: 2 padding: 2
        draw_bg +: {color: mod.browser_theme.dt_input_bg border_size: 1.0 border_color: mod.browser_theme.dt_hairline border_radius: 6.0}
    }
}
