#![forbid(unsafe_code)]

//! The vendor shim resolves element origins while it still has DOM objects. The
//! host validates the complete sequence before delivering any input to the page.
use crate::runner::{parse_json, Json};
use makepad_web_types::WebInputEvent as Event;
use std::collections::{HashMap, HashSet};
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
    function finish(id, error) {
      const pair = host.__wptTdPending.get(id);
      if (!pair) return;
      host.__wptTdPending.delete(id);
      if (error) pair.reject(new Error(error)); else pair.resolve();
    }
    host.__wptTdResolve = id => finish(id, null);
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
  driver.action_sequence = async function(actions, context) {
    const sources = actions.map(s => Object.assign({}, s, {
      actions: s.actions.map(a => position(a, context))
    }));
    const id = ++host.__wptTdNext;
    return new Promise((resolve, reject) => {
      host.__wptTdPending.set(id, {resolve, reject});
      console.log("__WPT_TD__:" + JSON.stringify({id, actions: sources}));
    });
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
  driver.set_permission = async function(params, context) {
    const p = await (context || window).navigator.permissions.query(params.descriptor);
    if (p.state !== params.state) throw new Error("Runtime does not support changing this permission");
  };
})();
"#;

#[derive(Clone, Default)]
pub(crate) struct InputState {
    pointers: HashMap<String, (f32, f32)>,
    modifiers: HashSet<(String, char)>,
    buttons: HashSet<(String, u8)>,
}

pub(crate) struct Tick {
    pub events: Vec<Event>,
    pub duration: Duration,
}

struct Source<'a> {
    kind: &'a str,
    id: &'a str,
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
                    let pos = self.pointers.entry(src.id.into()).or_default();
                    match a.get("origin").and_then(Json::as_str).unwrap_or("viewport") {
                        "pointer" => { x += pos.0; y += pos.1; }
                        "viewport" => {}
                        _ => return Err("invalid pointer origin"),
                    }
                    *pos = (x, y);
                    tick.events.push(Event::MouseMove { x, y });
                }
            }
            ("pointer", kind @ ("pointerDown" | "pointerUp")) => {
                let b = integer(a, "button")?;
                if !(0.0..=4.0).contains(&b) { return Err("invalid button"); }
                let button = b as u8;
                let pressed = (src.id.to_owned(), button);
                let changed = if kind == "pointerDown" { self.buttons.insert(pressed) } else { self.buttons.remove(&pressed) };
                if !changed { return Ok(()) }
                let (x,y) = self.pointers.get(src.id).copied().unwrap_or_default();
                tick.events.push(if kind == "pointerDown" { Event::MouseDown { x, y, button, clicks: 1 } }
                    else { Event::MouseUp { x, y, button } });
            }
            _ => return Err("invalid source action"),
        }
        Ok(())
    }

    pub fn decode(&mut self, payload: &str) -> Option<(u64, Result<Vec<Tick>, Error>)> {
        let json = parse_json(payload)?;
        let id = integer(&json, "id").ok()?;
        if id < 1.0 { return None }
        let plan = (|| {
            let mut sources = Vec::new();
            for s in json.get("actions").and_then(Json::as_arr).ok_or("missing input sources")? {
                let kind = string(s, "type")?;
                if !matches!(kind, "pointer" | "key" | "wheel" | "none") { return Err("unknown input source"); }
                if let Some(params) = s.get("parameters") {
                    if let Some(pointer) = params.get("pointerType") {
                        if kind != "pointer" || !matches!(pointer.as_str(), Some("mouse" | "touch" | "pen")) {
                            return Err("invalid pointer type");
                        }
                    }
                }
                let id = string(s, "id")?;
                if sources.iter().any(|s: &Source<'_>| s.id == id) { return Err("duplicate input source"); }
                let actions = s.get("actions").and_then(Json::as_arr).ok_or("missing actions")?;
                sources.push(Source { kind, id, actions });
            }
            let mut next = self.clone();
            let count = sources.iter().map(|s| s.actions.len()).max().unwrap_or(0);
            let mut ticks = Vec::with_capacity(count);
            for i in 0..count {
                let mut tick = Tick { events: Vec::new(), duration: Duration::ZERO };
                for src in &sources {
                    if let Some(a) = src.actions.get(i) { next.action(src, a, &mut tick)?; }
                }
                ticks.push(tick);
            }
            *self = next;
            Ok(ticks)
        })();
        Some((id as u64, plan))
    }
}
