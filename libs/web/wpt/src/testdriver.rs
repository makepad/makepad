#![forbid(unsafe_code)]

//! The vendor shim resolves element origins while it still has DOM objects. The
//! host validates the complete sequence before delivering any input to the page.
use crate::runner::{parse_json, Json};
use makepad_web_net::{is_potentially_trustworthy, CookieInfo, SameSite, SharedCookieJar, Url};
use makepad_web_runtime::RuntimeConfig;
use makepad_web_types::{ClipboardReadPolicy, MemoryClipboardHost, WebInputEvent as Event};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

pub(crate) const PREFIX: &str = "__WPT_TD__:";
pub(crate) const VENDOR: &str = r#"
(function () {
  const driver = window.test_driver_internal;
  driver.in_automation = true;
  const host = window.top || window;
  if (!host.__wptTdPending) {
    host.__wptTdPending = new Map();
    host.__wptTdNext = 0;
    function finish(id, error, value) {
      const pair = host.__wptTdPending.get(id);
      if (!pair) return;
      host.__wptTdPending.delete(id);
      if (error) pair.reject(new Error(error)); else pair.resolve(value);
    }
    host.__wptTdResolve = (id, value) => finish(id, null, value);
    host.__wptTdReject = (id, message) => finish(id, message);
  }
  function position(action, context) {
    if (action.type !== "pointerMove" && action.type !== "scroll") return action;
    let x = action.x, y = action.y, origin = action.origin || "viewport";
    if (origin === "pointer") return action;
    let view = context || window;
    if (typeof origin === "object") {
      const r = origin.getBoundingClientRect();
      view = origin.ownerDocument.defaultView || view;
      x += Math.floor((Math.max(0, r.left) + Math.min(view.innerWidth, r.right)) / 2);
      y += Math.floor((Math.max(0, r.top) + Math.min(view.innerHeight, r.bottom)) / 2);
    } else if (origin !== "viewport") throw new Error("invalid action origin");
    while (view && view.frameElement) {
      const frame = view.frameElement, r = frame.getBoundingClientRect();
      x += r.left + (frame.clientLeft || 0);
      y += r.top + (frame.clientTop || 0);
      view = frame.ownerDocument.defaultView;
    }
    return Object.assign({}, action, {x: Math.floor(x), y: Math.floor(y), origin: "viewport"});
  }
  function command(data) {
    const id = ++host.__wptTdNext;
    return new Promise((resolve, reject) => {
      const payload = JSON.stringify(Object.assign({id}, data));
      host.__wptTdPending.set(id, {resolve, reject});
      console.log("__WPT_TD__:" + payload);
    });
  }
  // Steps from the top document to the element: a child index, -1 into a shadow
  // root or -2 into a frame's document.
  function pathOf(element) {
    const path = [];
    let node = element;
    for (;;) {
      while (node.parentNode) {
        path.push(Array.prototype.indexOf.call(node.parentNode.childNodes, node));
        node = node.parentNode;
      }
      if (node.nodeType === 11 && node.host) { path.push(-1); node = node.host; continue; }
      const view = node.nodeType === 9 && node.defaultView;
      if (view && view.frameElement) { path.push(-2); node = view.frameElement; continue; }
      if (node.nodeType !== 9) throw new Error("no such element");
      return path.reverse();
    }
  }
  driver.get_computed_role = async element => command({computed: "role", path: pathOf(element)});
  driver.get_computed_label = async element => command({computed: "label", path: pathOf(element)});
  driver.get_named_cookie = async (name, context) =>
    JSON.parse(await command({namedCookie: name, url: (context || window).location.href}));
  driver.delete_all_cookies = async context =>
    command({deleteCookies: (context || window).location.href});
  driver.action_sequence = async function(actions, context) {
    const sources = actions.map(s => Object.assign({}, s, {
      actions: s.actions.map(a => position(a, context))
    }));
    return command({actions: sources});
  };
  driver.click = (element, coords) => driver.action_sequence([
    {type:"pointer", id:"mouse", actions:[
      {type:"pointerMove", x:coords.x, y:coords.y},
      {type:"pointerDown", button:0}, {type:"pointerUp", button:0}
    ]}
  ], element.ownerDocument.defaultView);
  driver.send_keys = function(element, keys) {
    element.focus();
    const actions = [], held = [];
    for (const value of keys) {
      if (value === "\uE000") {
        while (held.length) actions.push({type:"keyUp", value:held.pop()});
      } else {
        const modifier = ["\uE008", "\uE009", "\uE00A", "\uE03D"].includes(value);
        if (modifier && held.includes(value)) {
          held.splice(held.indexOf(value), 1);
          actions.push({type:"keyUp", value});
        } else {
          actions.push({type:"keyDown", value});
          if (modifier) held.push(value); else actions.push({type:"keyUp", value});
        }
      }
    }
    while (held.length) actions.push({type:"keyUp", value:held.pop()});
    return driver.action_sequence([{type:"key", id:"keyboard", actions}], element.ownerDocument.defaultView);
  };
  // A minimized window keeps its size: only its visibility changes.
  const windowRect = () => ({x: host.screenX, y: host.screenY, width: host.outerWidth, height: host.outerHeight});
  driver.get_window_rect = async () => windowRect();
  driver.minimize_window = async () => { await command({visible: 0}); return windowRect(); };
  driver.set_window_rect = async rect => {
    const now = windowRect();
    if (["x", "y", "width", "height"].some(k => rect[k] != null && rect[k] !== now[k])) throw new Error("Runtime does not support moving or resizing the window");
    await command({visible: 1});
    return now;
  };
  driver.set_permission = async function(params, context) {
    const state = async () => (await (context || window).navigator.permissions.query(params.descriptor)).state;
    if (await state() === params.state) return;
    await command({permission: String(params.descriptor.name), state: params.state});
    if (await state() !== params.state) throw new Error("Runtime does not support changing this permission");
  };
})();
"#;

/// What the page asked the host to do.
pub(crate) enum Command {
    Input(Vec<Tick>),
    /// The computed role (or accessible name) of the element at a path.
    Computed { label: bool, path: Vec<i32> },
    /// The answer, JSON text, which needs nothing from the page.
    Answer(String),
    /// The window is shown again, or minimized.
    Visible(bool),
    /// What the user decided for a permission; `None` is nothing yet.
    Permission { name: String, granted: Option<bool> },
}

/// The script that settles the page's promise for command `id`.
pub(crate) fn reply_script(id: u64, result: Result<Option<&str>, &str>) -> String {
    match result {
        Ok(Some(value)) => format!("window.__wptTdResolve({id}, {})", js_string(value)),
        Ok(None) => format!("window.__wptTdResolve({id})"),
        Err(reason) => format!("window.__wptTdReject({id}, {})", js_string(reason)),
    }
}

fn js_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub(crate) struct TestDriver {
    cookies: Arc<SharedCookieJar>,
    clipboard: Arc<MemoryClipboardHost>,
    state: InputState,
    /// A touch that moves scrolls what is under it.
    pub touch_scrolls: bool,
}

impl TestDriver {
    pub fn new(config: &mut RuntimeConfig) -> Self {
        let cookies = Arc::new(SharedCookieJar::in_memory());
        let clipboard = Arc::new(MemoryClipboardHost::default());
        config.shared_cookies = Some(cookies.clone());
        config.clipboard_host = Some(clipboard.clone());
        config.clipboard_read_policy = ClipboardReadPolicy::AllowAllForTests;
        Self { cookies, clipboard, state: InputState::default(), touch_scrolls: false }
    }

    pub fn clear_cookies(&self) {
        *self.cookies.lock().unwrap_or_else(|e| e.into_inner()) = Default::default();
    }

    pub fn reset(&mut self) {
        self.state = InputState::default();
        self.clipboard.set(Default::default());
    }

    /// The cookies WebDriver associates with the document at `href`: those of its host and
    /// scheme whose path covers it, HttpOnly ones included.
    fn visible_cookies(&self, href: &str) -> Result<Vec<CookieInfo>, Error> {
        let url = Url::parse(href).map_err(|_| "invalid cookie URL")?;
        if !matches!(url.scheme(), "http" | "https") { return Err("invalid cookie scheme"); }
        let host = url.host().ok_or("missing cookie host")?.to_string();
        let secure = is_potentially_trustworthy(&url);
        let jar = self.cookies.lock().unwrap_or_else(|e| e.into_inner());
        Ok(jar.cookies_for_host(&host).into_iter().filter(|c| {
            (!c.secure || secure) && url.path().strip_prefix(&c.path)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/') || c.path.ends_with('/'))
        }).collect())
    }

    // WebDriver deletes the cookies associated with this document, including
    // HttpOnly cookies. Other paths and origins share the same session jar.
    fn delete_cookies(&self, href: &str) -> Result<Vec<Tick>, Error> {
        let cookies = self.visible_cookies(href)?;
        let mut jar = self.cookies.lock().unwrap_or_else(|e| e.into_inner());
        for c in cookies { jar.delete_cookie(&c.domain, c.host_only, &c.path, &c.name); }
        Ok(Vec::new())
    }

    /// WebDriver's cookie object of the first visible cookie called `name`, or `null`.
    fn named_cookie(&self, href: &str, name: &str) -> Result<String, Error> {
        let Some(c) = self.visible_cookies(href)?.into_iter().find(|c| c.name == name) else { return Ok("null".into()) };
        let same_site = match c.same_site { SameSite::Strict => "Strict", SameSite::Lax => "Lax", SameSite::None => "None" };
        let expiry = c.expires.map_or_else(String::new, |t| format!(",\"expiry\":{t}"));
        Ok(format!(
            "{{\"name\":{},\"value\":{},\"path\":{},\"domain\":{},\"secure\":{},\"httpOnly\":{},\"sameSite\":\"{same_site}\"{expiry}}}",
            js_string(&c.name), js_string(&c.value), js_string(&c.path), js_string(&c.domain), c.secure, c.http_only,
        ))
    }

    pub fn decode(&mut self, payload: &str) -> Option<(u64, Result<Command, Error>)> {
        let json = parse_json(payload)?;
        let id = integer(&json, "id").ok()?;
        if id < 1.0 { return None }
        let text = |field: &str| json.get(field).and_then(Json::as_str);
        let plan = if let Some(actions) = json.get("actions") {
            self.state.sequence(actions, self.touch_scrolls).map(Command::Input)
        } else if let Some(kind) = json.get("computed") {
            computed_query(kind, json.get("path"))
        } else if let Some(name) = text("namedCookie") {
            text("url").ok_or("missing cookie URL").and_then(|u| self.named_cookie(u, name)).map(Command::Answer)
        } else if json.get("deleteCookies").is_some() {
            text("deleteCookies").ok_or("missing cookie URL").and_then(|u| self.delete_cookies(u)).map(Command::Input)
        } else if let Some(name) = text("permission") {
            match text("state") {
                Some("granted") => Ok(Some(true)),
                Some("denied") => Ok(Some(false)),
                Some("prompt") => Ok(None),
                _ => Err("invalid permission state"),
            }.map(|granted| Command::Permission { name: name.into(), granted })
        } else if let Ok(visible) = integer(&json, "visible") {
            Ok(Command::Visible(visible != 0.0))
        } else {
            Err("invalid driver command")
        };
        Some((id as u64, plan))
    }
}

fn computed_query(kind: &Json, path: Option<&Json>) -> Result<Command, Error> {
    let label = match kind.as_str() {
        Some("role") => false,
        Some("label") => true,
        _ => return Err("unknown computed property"),
    };
    let path = path.and_then(Json::as_arr).ok_or("missing element path")?
        .iter().map(|n| n.as_f64().filter(|n| n.fract() == 0.0).map(|n| n as i32).ok_or("invalid element path"))
        .collect::<Result<_, _>>()?;
    Ok(Command::Computed { label, path })
}

#[derive(Clone, Default)]
struct Pointer {
    position: (f32, f32),
    buttons: u8,
    pressed_at: (f32, f32),
    scrolling: bool,
}

#[derive(Clone, Default)]
struct InputState {
    default_mouse: Pointer,
    pointers: HashMap<String, Pointer>,
    modifiers: HashSet<(String, char)>,
}

pub(crate) struct Tick {
    pub events: Vec<Event>,
    /// A touch scrolls from before the events on, or no longer after them.
    pub touch_scroll: Option<bool>,
    pub duration: Duration,
}

struct Source<'a> {
    kind: &'a str,
    id: &'a str,
    default_mouse: bool,
    scrolls: bool,
    actions: &'a [Json],
}

type Error = &'static str;

fn string<'a>(v: &'a Json, field: &str) -> Result<&'a str, Error> {
    v.get(field).and_then(Json::as_str).ok_or("missing string field")
}

fn integer(v: &Json, name: &str) -> Result<f64, Error> {
    v.get(name).and_then(Json::as_f64).filter(|n| n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_991.0)
        .ok_or("invalid integer")
}

fn key_value(ch: char) -> Result<(String, String), Error> {
    let n = ch as u32;
    let pair = match n {
        0xe001 => ("Cancel", "Pause"), 0xe002 => ("Help", "Help"), 0xe003 => ("Backspace", "Backspace"),
        0xe004 => ("Tab", "Tab"), 0xe005 => ("Clear", "Numpad5"), 0xe006 => ("Enter", "Enter"),
        0xe007 => ("Enter", "NumpadEnter"), 0xe008 => ("Shift", "ShiftLeft"), 0xe009 => ("Control", "ControlLeft"),
        0xe00a => ("Alt", "AltLeft"), 0xe00b => ("Pause", "Pause"), 0xe00c => ("Escape", "Escape"),
        0xe00d => (" ", "Space"), 0xe00e => ("PageUp", "PageUp"), 0xe00f => ("PageDown", "PageDown"),
        0xe010 => ("End", "End"), 0xe011 => ("Home", "Home"), 0xe012 => ("ArrowLeft", "ArrowLeft"),
        0xe013 => ("ArrowUp", "ArrowUp"), 0xe014 => ("ArrowRight", "ArrowRight"), 0xe015 => ("ArrowDown", "ArrowDown"),
        0xe016 => ("Insert", "Insert"), 0xe017 => ("Delete", "Delete"), 0xe018 => (";", "Semicolon"),
        0xe019 => ("=", "Equal"), 0xe01a..=0xe023 => return Ok(((n-0xe01a).to_string(),format!("Numpad{}",n-0xe01a))),
        0xe024 => ("*", "NumpadMultiply"), 0xe025 => ("+", "NumpadAdd"), 0xe026 => (",", "NumpadComma"),
        0xe027 => ("-", "NumpadSubtract"), 0xe028 => (".", "NumpadDecimal"), 0xe029 => ("/", "NumpadDivide"),
        0xe031..=0xe03c => { let f = format!("F{}", n-0xe030); return Ok((f.clone(), f)); }
        0xe03d => ("Meta", "MetaLeft"), 0xe040 => ("ZenkakuHankaku", "ZenkakuHankaku"),
        0xe050 => ("Shift", "ShiftRight"), 0xe051 => ("Control", "ControlRight"), 0xe052 => ("Alt", "AltRight"),
        0xe053 => ("Meta", "MetaRight"), 0xe054 => ("PageUp", "Numpad9"), 0xe055 => ("PageDown", "Numpad3"),
        0xe056 => ("End", "Numpad1"), 0xe057 => ("Home", "Numpad7"), 0xe058 => ("ArrowLeft", "Numpad4"),
        0xe059 => ("ArrowUp", "Numpad8"), 0xe05a => ("ArrowRight", "Numpad6"), 0xe05b => ("ArrowDown", "Numpad2"),
        0xe05c => ("Insert", "Numpad0"), 0xe05d => ("Delete", "NumpadDecimal"),
        0xe000..=0xe05d => return Err("unassigned WebDriver key"),
        _ => {
            let code = if ch.is_ascii_alphabetic() { format!("Key{}", ch.to_ascii_uppercase()) }
                else if ch.is_ascii_digit() { format!("Digit{ch}") }
                else { match ch { ' ' => "Space", '.' => "Period", ',' => "Comma", '-' => "Minus",
                    '=' => "Equal", '/' => "Slash", ';' => "Semicolon", _ => "" }.into() };
            return Ok((ch.to_string(), code));
        }
    };
    Ok((pair.0.into(), pair.1.into()))
}

impl InputState {
    fn pointer(&mut self, src: &Source<'_>) -> &mut Pointer {
        if src.default_mouse { &mut self.default_mouse } else { self.pointers.entry(src.id.into()).or_default() }
    }

    fn key(&mut self, id: &str, action: &Json, down: bool, out: &mut Vec<Event>) -> Result<(), Error> {
        let value = string(action, "value")?;
        let mut chars = value.chars();
        let ch = chars.next().ok_or("empty key")?;
        if chars.next().is_some() { return Err("invalid key value"); }
        if ch == '\u{e000}' { return Ok(()) }
        let (mut key, code) = key_value(ch)?;
        if matches!(key.as_str(), "Shift" | "Alt" | "Control" | "Meta") {
            if down { self.modifiers.insert((id.into(), ch)); } else { self.modifiers.remove(&(id.into(), ch)); }
        }
        let held = |left, right| self.modifiers.iter().any(|(_, k)| *k == left || *k == right);
        let shift = held('\u{e008}', '\u{e050}');
        let ctrl = held('\u{e009}', '\u{e051}');
        let alt = held('\u{e00a}', '\u{e052}');
        let meta = held('\u{e03d}', '\u{e053}');
        if shift && ch.is_ascii_alphabetic() { key.make_ascii_uppercase(); }
        if down {
            let text = (key.chars().count() == 1 && !ctrl && !meta && !alt).then(|| key.clone());
            out.push(Event::KeyDown { key, code, ctrl, alt, meta, shift });
            if let Some(text) = text { out.push(Event::TextInput { text }); }
        } else { out.push(Event::KeyUp { key, code, ctrl, alt, meta, shift }); }
        Ok(())
    }

    fn action(&mut self, src: &Source<'_>, a: &Json, tick: &mut Tick) -> Result<(), Error> {
        if a.get("duration").is_some() {
            let ms = integer(a, "duration")?;
            if ms < 0.0 { return Err("negative duration"); }
            tick.duration = tick.duration.max(Duration::from_millis(ms as u64));
        }
        match (src.kind, string(a, "type")?) {
            (_, "pause") => {}
            ("key", kind @ ("keyDown" | "keyUp")) => self.key(src.id, a, kind == "keyDown", &mut tick.events)?,
            ("pointer", "pointerMove") | ("wheel", "scroll") => {
                let (mut x, mut y) = (integer(a, "x")? as f32, integer(a, "y")? as f32);
                if src.kind == "wheel" {
                    tick.events.push(Event::Wheel { x, y, dx: integer(a, "deltaX")? as f32, dy: integer(a, "deltaY")? as f32 });
                } else {
                    let pointer = self.pointer(src);
                    let pos = pointer.position;
                    match a.get("origin").and_then(Json::as_str).unwrap_or("viewport") {
                        "pointer" => { x += pos.0; y += pos.1; }
                        "viewport" => {}
                        _ => return Err("invalid pointer origin"),
                    }
                    pointer.position = (x, y);
                    tick.events.push(Event::MouseMove { x, y });
                    if src.scrolls && pointer.buttons != 0 {
                        pointer.scrolling = true;
                        tick.touch_scroll = Some(true);
                        let from = pointer.pressed_at;
                        tick.events.push(Event::Wheel { x: from.0, y: from.1, dx: pos.0 - x, dy: pos.1 - y });
                    }
                }
            }
            ("pointer", kind @ ("pointerDown" | "pointerUp")) => {
                let b = integer(a, "button")?;
                if !(0.0..=4.0).contains(&b) { return Err("invalid button"); }
                let button = b as u8;
                let pointer = self.pointer(src);
                let bit = 1 << button;
                if (pointer.buttons & bit != 0) == (kind == "pointerDown") { return Ok(()) }
                pointer.buttons ^= bit;
                let (x,y) = pointer.position;
                if kind == "pointerDown" { pointer.pressed_at = (x, y); }
                else if std::mem::take(&mut pointer.scrolling) { tick.touch_scroll = Some(false); }
                tick.events.push(if kind == "pointerDown" { Event::MouseDown { x, y, button, clicks: 1 } }
                    else { Event::MouseUp { x, y, button } });
            }
            _ => return Err("invalid source action"),
        }
        Ok(())
    }

    fn sequence(&mut self, actions: &Json, touch_scrolls: bool) -> Result<Vec<Tick>, Error> {
        let mut sources = Vec::new();
        let mut ids = HashSet::new();
        let mut generated = None;
        for s in actions.as_arr().ok_or("missing input sources")? {
            let kind = string(s, "type")?;
            if !matches!(kind, "pointer" | "key" | "wheel" | "none") { return Err("unknown input source"); }
            let pointer = s.get("parameters").and_then(|p| p.get("pointerType"));
            if let Some(pointer) = pointer {
                if kind != "pointer" || !matches!(pointer.as_str(), Some("mouse" | "touch" | "pen")) {
                    return Err("invalid pointer type");
                }
            }
            let id = string(s, "id")?;
            if !ids.insert(id) { return Err("duplicate input source"); }
            // testdriver-actions.js starts each builder with a numbered "none"
            // source and increments that counter for every unnamed source.
            // A new builder's default mouse can release the previous one's press.
            let number = id.parse::<u64>().ok();
            let implicit = generated.is_some() && number == generated;
            if (sources.is_empty() && kind == "none") || implicit {
                generated = number.and_then(|n| n.checked_add(1));
            }
            let default_mouse = implicit && kind == "pointer" && pointer.and_then(Json::as_str).unwrap_or("mouse") == "mouse";
            let actions = s.get("actions").and_then(Json::as_arr).ok_or("missing actions")?;
            let scrolls = touch_scrolls && pointer.and_then(Json::as_str) == Some("touch");
            sources.push(Source { kind, id, default_mouse, scrolls, actions });
        }
        let mut next = self.clone();
        let count = sources.iter().map(|s| s.actions.len()).max().unwrap_or(0);
        let mut ticks = Vec::with_capacity(count);
        for i in 0..count {
            let mut tick = Tick { events: Vec::new(), touch_scroll: None, duration: Duration::ZERO };
            for src in &sources {
                if let Some(a) = src.actions.get(i) { next.action(src, a, &mut tick)?; }
            }
            ticks.push(tick);
        }
        *self = next;
        Ok(ticks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_pointers_keep_their_own_offsets_and_buttons_across_sends() {
        let mut state = InputState::default();
        let send = |state: &mut InputState, actions: &str| state.sequence(&parse_json(actions).unwrap(), false);
        let ticks = send(&mut state, r#"[
            {"type":"pointer","id":"a","actions":[{"type":"pointerMove","x":8,"y":3},{"type":"pointerDown","button":0}]},
            {"type":"pointer","id":"b","actions":[{"type":"pointerMove","x":2,"y":9},{"type":"pointerDown","button":0}]}
        ]"#).unwrap();
        assert_eq!(ticks[1].events, [
            Event::MouseDown { x: 8., y: 3., button: 0, clicks: 1 },
            Event::MouseDown { x: 2., y: 9., button: 0, clicks: 1 },
        ]);
        assert!(send(&mut state, r#"[
            {"type":"pointer","id":"b","actions":[{"type":"pointerUp","button":0},{"type":"pointerUp","button":9}]}
        ]"#).is_err());
        let ticks = send(&mut state, r#"[
            {"type":"pointer","id":"b","actions":[{"type":"pointerMove","origin":"pointer","x":1,"y":-2},{"type":"pointerUp","button":0}]},
            {"type":"pointer","id":"a","actions":[{"type":"pointerUp","button":0},{"type":"pointerUp","button":0}]}
        ]"#).unwrap();
        assert_eq!(ticks[0].events, [Event::MouseMove { x: 3., y: 7. }, Event::MouseUp { x: 8., y: 3., button: 0 }]);
        assert_eq!(ticks[1].events, [Event::MouseUp { x: 3., y: 7., button: 0 }]);
    }

    #[test]
    fn fresh_actions_builder_releases_the_default_mouse() {
        let mut state = InputState::default();
        state.sequence(&parse_json(r#"[
            {"type":"none","id":"0","actions":[{"type":"pause"}]},
            {"type":"pointer","id":"1","parameters":{"pointerType":"mouse"},
             "actions":[{"type":"pointerMove","x":5,"y":6},{"type":"pointerDown","button":0}]}
        ]"#).unwrap(), false).unwrap();
        let release = parse_json(r#"[
            {"type":"none","id":"2","actions":[{"type":"pause"}]},
            {"type":"pointer","id":"3","parameters":{"pointerType":"mouse"},"actions":[{"type":"pointerUp","button":0}]}
        ]"#).unwrap();
        assert_eq!(state.sequence(&release, false).unwrap()[0].events, [Event::MouseUp { x: 5., y: 6., button: 0 }]);
        assert!(state.sequence(&release, false).unwrap()[0].events.is_empty());
    }

    #[test]
    fn a_touch_that_moves_scrolls_where_it_was_pressed_until_it_lifts() {
        let mut state = InputState::default();
        let ticks = state.sequence(&parse_json(r#"[{"type":"pointer","id":"t","parameters":{"pointerType":"touch"},"actions":[
            {"type":"pointerMove","x":50,"y":90},{"type":"pointerDown","button":0},
            {"type":"pointerMove","x":48,"y":20},{"type":"pointerUp","button":0}]}]"#).unwrap(), true).unwrap();
        let scrolls: Vec<_> = ticks.iter().map(|t| t.touch_scroll).collect();
        assert_eq!(scrolls, [None, None, Some(true), Some(false)]);
        assert_eq!(ticks[2].events, [Event::MouseMove { x: 48., y: 20. }, Event::Wheel { x: 50., y: 90., dx: 2., dy: 70. }]);
    }

    #[test]
    fn cookie_deletion_includes_http_only_and_respects_scope() {
        let driver = TestDriver::new(&mut RuntimeConfig::default());
        let url = Url::parse("https://a.example.test/path/page").unwrap();
        let other = Url::parse("https://b.example.test/path/page").unwrap();
        {
            let mut jar = driver.cookies.lock().unwrap();
            assert!(jar.set_cookie(&url, "hidden=1; HttpOnly; Path=/path"));
            assert!(jar.set_cookie(&url, "sealed=2; Secure; Path=/"));
            assert!(jar.set_cookie(&url, "elsewhere=3; Path=/pa"));
            assert!(jar.set_cookie(&other, "other=4; Path=/"));
        }
        let hidden = driver.named_cookie("https://a.example.test/path/page", "hidden").unwrap();
        assert!(hidden.starts_with(r#"{"name":"hidden","value":"1","path":"/path","domain":""#), "{hidden}");
        assert!(hidden.contains(r#""secure":false,"httpOnly":true,"sameSite":""#), "{hidden}");
        assert_eq!(driver.named_cookie("https://a.example.test/path/page", "other").unwrap(), "null");
        driver.delete_cookies("http://a.example.test/path/page").unwrap();
        assert_eq!(driver.cookies.lock().unwrap().cookie_header(&url), "sealed=2");
        driver.delete_cookies("https://a.example.test/path/page").unwrap();
        let jar = driver.cookies.lock().unwrap();
        assert_eq!(jar.cookie_header(&url), "");
        assert_eq!(jar.cookie_header(&other), "other=4");
        assert_eq!(jar.cookie_header(&Url::parse("https://a.example.test/pa").unwrap()), "elsewhere=3");
    }

    #[test]
    fn computed_queries_carry_the_element_path_and_replies_are_quoted() {
        let mut driver = TestDriver::new(&mut RuntimeConfig::default());
        let query = |driver: &mut TestDriver, text: &str| driver.decode(text).unwrap().1;
        let Ok(Command::Computed { label, path }) = query(&mut driver, r#"{"id":3,"computed":"label","path":[1,1,0,-1,2]}"#) else { panic!() };
        assert!(label);
        assert_eq!(path, [1, 1, 0, -1, 2]);
        assert!(matches!(query(&mut driver, r#"{"id":4,"computed":"role","path":[]}"#), Ok(Command::Computed { label: false, .. })));
        assert!(query(&mut driver, r#"{"id":5,"computed":"colour","path":[]}"#).is_err());
        assert!(query(&mut driver, r#"{"id":6,"computed":"role","path":[1.5]}"#).is_err());
        assert!(matches!(query(&mut driver, r#"{"id":7,"visible":0}"#), Ok(Command::Visible(false))));
        assert!(matches!(query(&mut driver, r#"{"id":8,"permission":"push","state":"denied"}"#),
            Ok(Command::Permission { name, granted: Some(false) }) if name == "push"));
        assert!(matches!(query(&mut driver, r#"{"id":9,"permission":"push","state":"prompt"}"#), Ok(Command::Permission { granted: None, .. })));
        assert!(query(&mut driver, r#"{"id":10,"permission":"push","state":"maybe"}"#).is_err());
        assert_eq!(reply_script(7, Ok(Some("a \"b\"\n\\"))), "window.__wptTdResolve(7, \"a \\\"b\\\"\\u000a\\\\\")");
        assert_eq!(reply_script(8, Ok(None)), "window.__wptTdResolve(8)");
        assert_eq!(reply_script(9, Err("no such element")), "window.__wptTdReject(9, \"no such element\")");
    }
}
