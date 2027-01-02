//! Shared closed tool vocabulary, wire arguments, result formatting and screenshot marks.
#![forbid(unsafe_code)]

use makepad_ai_services::wire::{Risk, ServiceCall, ServiceManifest, ToolDef, ToolResult};
use makepad_strict_json::{self as json, obj, s, Value};
use makepad_web_types::{self as wt, *};
use makepad_ai_services::{pictures::{fit_pictures, RgbaPicture}, wire::MAX_RESULT_IMAGE_BYTES};
use makepad_web_runtime::{
    format_diff_compact, format_diff_json, format_snapshot_compact, format_snapshot_json,
    sanitize_untrusted, SiteQuery, SiteReply,
};
use std::time::{Duration, Instant};
use crate::{
    AgentEngine, AgentSessionId, BrowserHost, ContextId, Error, FrameId, ScreenshotOptions,
    SnapshotFormat, SnapshotOptions, TabId, TargetAddress, WaitCondition,
};

const ACTIONS: &str = "action:click|double_click|hover|focus|type_text|clear_and_fill|press_key|select_option|set_checked|set_range|scroll_into_view|scroll_by ref:str snapshot_id:uint css:str role:str name:str name_contains:str nth:uint text:str key:str code:str shift:bool ctrl:bool alt:bool meta:bool value:str label:str index:uint checked:bool number:num button:uint dx:num dy:num align:start|nearest|center|end submit:bool return_diff:bool";

struct Spec {
    name: &'static str,
    description: &'static str,
    risk: Risk,
    fields: &'static str,
    required: &'static [&'static str],
}

macro_rules! tool {
    ($name:literal, $description:literal, $risk:ident, $fields:expr $(, $required:literal)*) => {
        Spec {name: $name, description: $description, risk: Risk::$risk, fields: $fields, required: &[$($required),*]}
    };
}
const TOOLS: &[Spec] = &[
    tool!("webmcp_list", "List untrusted WebMCP tools on the tab, optionally for one frame.", Read, "context_id:uint tab_id:uint frame_id:uint"),
    tool!("webmcp_call", "Run one WebMCP tool on its original document after host confirmation.", Destructive,
        "context_id:uint tab_id:uint frame_id:uint expected_origin:str expected_doc_incarnation:uint name:str arguments:object",
        "context_id", "tab_id", "frame_id", "expected_origin", "expected_doc_incarnation", "name", "arguments"),
    tool!("page", "Read the page title, URL and navigation state.", Read, ""),
    tool!("tabs", "List browser tabs with their stable IDs and active status.", Read, ""),
    tool!("navigate", "Navigate the tab to HTTP(S) or about:blank.", Act, "url:str wait_settled:bool timeout_ms:uint", "url"),
    tool!("new_tab", "Open a browser tab, optionally in the background.", Act, "url:str activate:bool", "url"),
    tool!("switch_tab", "Activate a tab by ID or zero-based index.", Act, "tab_id:uint index:uint"),
    tool!("close_tab", "Close a tab by ID.", Act, "tab_id:uint"),
    tool!("history", "Move through history, reload or stop loading.", Act, "op:back|forward|reload|stop", "op"),
    tool!("snapshot", "Read accessible page content and element references, or changes since a snapshot.", Read,
        "format:compact|json diff:bool since_snapshot_id:uint interactive_only:bool viewport_only:bool max_nodes:uint max_bytes:uint root_ref:str root_css:str cursor:uint"),
    tool!("act", "Perform one semantic action using a snapshot ref, CSS selector or accessible role and name.", Act, ACTIONS, "action"),
    tool!("batch", "Run up to 64 semantic actions in order on one page.", Act,
        "actions:actions stop_on_error:bool stop_on_navigation:bool return_diff:bool", "actions"),
    tool!("wait", "Wait for a page condition and quiet interval.", Read,
        "condition:settled|load_complete|selector_visible|selector_hidden|role_name|text_present|url_contains|network_idle|frame_committed selector:str role:str text:str timeout_ms:uint quiet_ms:uint ignore_animations:bool after_rev:uint"),
    tool!("screenshot", "Capture the page, optionally marked with element references.", Read, "som:bool scale:num interactive_only:bool"),
    tool!("console_tail", "Read recent console messages after a sequence number.", Read, "limit:uint min_level:uint since_seq:uint"),
    tool!("network_tail", "Read sanitized request summaries after a request ID.", Read, "limit:uint only_errors:bool since_id:uint"),
    tool!("som_overlay", "Show or hide element reference badges on the live page.", Act, "enabled:bool", "enabled"),
];

fn fields(spec: &str) -> impl Iterator<Item = (&str, &str)> {
    spec.split_ascii_whitespace().map(|field| field.split_once(':').unwrap())
}

fn schema(spec: &str, required: &[&str]) -> Value {
    let properties = fields(spec)
        .map(|(key, kind)| {
            let field = match kind {
                "actions" => obj(vec![
                    ("type", s("array")),
                    ("minItems", Value::Int(1)),
                    ("maxItems", Value::Int(64)),
                    ("items", schema(ACTIONS, &["action"])),
                ]),
                "object" => obj(vec![("type", s("object"))]),
                "uint" => obj(vec![("type", s("integer")), ("minimum", Value::Int(0))]),
                "str" => obj(vec![("type", s("string"))]),
                "bool" => obj(vec![("type", s("boolean"))]),
                "num" => obj(vec![("type", s("number"))]),
                choices => obj(vec![("type", s("string")), ("enum", Value::Arr(choices.split('|').map(s).collect()))]),
            };
            (key.to_owned(), field)
        })
        .collect();
    obj(vec![
        ("type", s("object")),
        ("properties", Value::Obj(properties)),
        ("required", Value::Arr(required.iter().map(|k| s(*k)).collect())),
        ("additionalProperties", Value::Bool(false)),
    ])
}

fn tools(targeted: bool) -> impl Iterator<Item = &'static Spec> {
    TOOLS.iter().filter(move |t| !targeted || !matches!(t.name, "switch_tab" | "som_overlay"))
}

impl Spec {
    fn arguments(&self, targeted: bool) -> (String, Vec<&'static str>) {
        let mut spec = self.fields.to_owned();
        let mut required = self.required.to_vec();
        if targeted {
            spec = spec.split_ascii_whitespace()
                .filter(|field| !matches!(*field, "activate:bool" | "scale:num" | "return_diff:bool"))
                .collect::<Vec<_>>().join(" ");
            if self.name == "screenshot" {
                spec.push_str(" target_ref:str css:str snapshot_id:uint full_page:bool contrast:bool max_pixels:uint max_bytes:uint");
            }
            for name in ["context_id", "tab_id", "frame_id"] {
                if !fields(&spec).any(|(key, _)| key == name) {
                    spec.push_str(&format!(" {name}:uint"));
                }
                if !(self.name == "webmcp_list" && name == "frame_id") && !required.contains(&name) {
                    required.push(name);
                }
            }
        }
        (spec, required)
    }
}

fn service(targeted: bool) -> ServiceManifest {
    tools(targeted).fold(
        ServiceManifest::new(
            "browser",
            "Browser",
            "Read and operate tabs and the accessible page in the browser.",
        ),
        |manifest, spec| {
            let (fields, required) = spec.arguments(targeted);
            manifest.with_tool(ToolDef::new(
                spec.name,
                spec.description,
                schema(&fields, &required).to_json(),
                spec.risk,
            ))
        },
    )
}

pub fn manifest() -> ServiceManifest { service(false) }

/// No focused tab or live overlay exists on a headless control worker.
pub fn headless_manifest() -> ServiceManifest { service(true) }

/// Shared with the CLI adapter so a string that looks numeric remains text.
pub fn field_kind(tool: &str, name: &str) -> Option<&'static str> {
    fields(TOOLS.iter().find(|t| t.name == tool)?.fields).find(|(k, _)| *k == name).map(|(_, kind)| kind)
}

fn validate(v: &Value, spec: &str, required: &[&str]) -> Result<(), String> {
    let Value::Obj(args) = v else { return Err("arguments must be a JSON object".into()) };
    for key in required {
        if v.get(key).is_none() {
            return Err(format!("missing argument `{key}`"));
        }
    }
    for (key, value) in args {
        let kind = fields(spec).find(|(name, _)| *name == key).ok_or_else(|| format!("unknown argument `{key}`"))?.1;
        let valid = match kind {
            "actions" => {
                let items = value.as_arr().ok_or("actions must be an array")?;
                if items.is_empty() || items.len() > 64 {
                    return Err("a batch requires 1 to 64 actions".into());
                }
                for item in items {
                    validate(item, ACTIONS, &["action"])?;
                }
                true
            }
            "object" => matches!(value, Value::Obj(_)),
            "uint" => value.as_u64().is_some(),
            "num" => matches!(value, Value::Int(_) | Value::F64(_)),
            "str" => value.as_str().is_some(),
            "bool" => value.as_bool().is_some(),
            choices => value.as_str().is_some_and(|s| choices.split('|').any(|c| c == s)),
        };
        if !valid {
            return Err(format!("invalid value for `{key}` (expected {kind})"));
        }
    }
    Ok(())
}

/// Remember the claimed frame while turning a stitched ref into the site's local ref.
/// A batch is always addressed to one frame.
fn local_refs(v: &mut Value, claimed: &mut Option<FrameId>) -> Result<(), String> {
    let Value::Obj(fields) = v else { return Ok(()) };
    for (key, value) in fields {
        match (key.as_str(), value) {
            ("actions", Value::Arr(items)) => {
                for item in items { local_refs(item, claimed)?; }
            }
            ("ref" | "root_ref" | "target_ref", Value::Str(tag)) => {
                let Some((frame, local)) = tag.strip_prefix('f').and_then(|tag| tag.split_once(':')) else { continue };
                let frame = FrameId(frame.parse().map_err(|_| "invalid frame ref")?);
                if claimed.is_some_and(|prior| prior != frame) { return Err("refs to different frames".into()); }
                *claimed = Some(frame);
                *tag = WebA11yRef::parse_tag(local).ok_or("invalid element ref")?.format_tag();
            }
            _ => {}
        }
    }
    Ok(())
}

pub struct Args(pub Value, Option<FrameId>);
impl Args {
    pub fn parse(call: &ServiceCall) -> Result<Self, ToolResult> {
        Self::checked(call, false)
    }
    pub fn parse_targeted(call: &ServiceCall) -> Result<Self, ToolResult> {
        Self::checked(call, true)
    }
    fn checked(call: &ServiceCall, targeted: bool) -> Result<Self, ToolResult> {
        let fail = |e| ToolResult::refused(&call.call_id, e);
        let spec = tools(targeted)
            .find(|spec| spec.name == call.tool)
            .ok_or_else(|| fail(format!("unknown browser tool `{}`", call.tool)))?;
        let mut args = if call.tool == "webmcp_call" {
            json::parse_depth(call.args.as_bytes(), json::TOOL_JSON_DEPTH)
        } else {
            json::parse(call.args.as_bytes())
        }.map_err(|e| fail(e.into()))?;
        let (fields, required) = spec.arguments(targeted);
        // Only the adapter's held subscription uses this form. It is not a
        // parameter of the one-shot tool advertised to the model.
        if !targeted && spec.name == "webmcp_list" && call.origin == makepad_ai_services::CallOrigin::Remote
            && args == obj(vec![("watch", Value::Bool(true))]) { return Ok(Self(args, None)); }
        validate(&args, &fields, &required).map_err(fail)?;
        let mut claimed = None;
        if targeted { local_refs(&mut args, &mut claimed).map_err(fail)?; }
        Ok(Self(args, claimed))
    }
    /// The caller's session comes from the authenticated connection, never tool arguments.
    pub fn target<H: BrowserHost>(&self, engine: &AgentEngine<H>, session: AgentSessionId) -> Result<TargetAddress, Error> {
        let id = |name| self.uint(name).ok_or(Error::Invalid("missing target address"));
        let target = engine.target(session, ContextId(id("context_id")?), TabId(id("tab_id")?), FrameId(id("frame_id")?))?;
        if let Some(frame) = self.1 {
            let root = engine.validate(&target)?.root_frame_id;
            let expected = if target.frame_id == root { FrameId(0) } else { target.frame_id };
            if frame != expected { return Err(Error::Denied); }
        }
        Ok(target)
    }
    pub fn string(&self, k: &str) -> Option<&str> {
        self.0.get(k)?.as_str()
    }
    pub fn required(&self, k: &str) -> Result<&str, String> {
        self.string(k).ok_or_else(|| format!("missing `{k}`"))
    }
    pub fn flag(&self, k: &str, default: bool) -> bool {
        self.0.get(k).and_then(Value::as_bool).unwrap_or(default)
    }
    pub fn uint(&self, k: &str) -> Option<u64> {
        self.0.get(k)?.as_u64()
    }
    pub fn number(&self, k: &str) -> Option<f64> {
        match self.0.get(k)? {
            Value::F64(v) => Some(*v),
            Value::Int(v) => Some(*v as f64),
            _ => None,
        }
    }
    fn role(&self) -> Result<Option<WebA11yRole>, String> {
        self.string("role").map(|r| WebA11yRole::from_str(r).ok_or_else(|| format!("unknown role `{r}`"))).transpose()
    }
    pub fn filter(&self) -> Result<WebA11yFilter, String> {
        let root = match (self.string("root_ref"), self.string("root_css")) {
            (Some(tag), None) => Some(ref_locator(tag, None)?),
            (None, Some(css)) => Some(AiLocator::Css { selector: css.into(), nth: 0 }),
            (None, None) => None,
            _ => return Err("provide a single snapshot root".into()),
        };
        let mut filter = WebA11yFilter {
            viewport_only: self.flag("viewport_only", false),
            interactive_only: self.flag("interactive_only", false),
            root,
            ..Default::default()
        };
        if let Some(n) = self.uint("max_nodes") {
            filter.limits.max_nodes = n.try_into().map_err(|_| "invalid max_nodes")?;
        }
        if let Some(n) = self.uint("max_bytes") {
            filter.limits.max_snapshot_bytes = n.try_into().map_err(|_| "invalid max_bytes")?;
        }
        Ok(filter)
    }
    pub fn snapshot_query(&self, last: Option<u64>) -> Result<SiteQuery, String> {
        let mut filter = self.filter()?;
        let diff = self.flag("diff", false) || self.uint("since_snapshot_id").is_some();
        if let Some(cursor) = self.uint("cursor") {
            let Some(AiLocator::Ref { snapshot_id, .. }) = &mut filter.root else {
                return Err("select continuation requires root_ref".into());
            };
            if diff { return Err("a continuation cannot change to a diff".into()); }
            *snapshot_id = Some(cursor);
        }
        if diff {
            Ok(SiteQuery::A11yDiff { since_snapshot_id: self.uint("since_snapshot_id").or(last), filter })
        } else {
            if filter.root.is_some() {
                // Reserve the cursor and truncated-option count in the response envelope.
                filter.limits.max_snapshot_bytes = filter.limits.max_snapshot_bytes.saturating_sub(
                    format!(",\"cursor\":{},\"truncated_options\":{}", u64::MAX, usize::MAX).len());
            }
            Ok(SiteQuery::A11ySnapshot { filter })
        }
    }
    pub fn snapshot_options(&self, last: Option<u64>) -> Result<SnapshotOptions, String> {
        let mut filter = self.filter()?;
        if let Some(AiLocator::Ref { snapshot_id, .. }) = &mut filter.root {
            *snapshot_id = Some(last.ok_or("read a browser snapshot before using a ref")?);
        }
        let since_snapshot_id = self.uint("since_snapshot_id").or_else(|| last.filter(|_| self.flag("diff", false)));
        let format = if self.string("format") == Some("json") { SnapshotFormat::Json } else { SnapshotFormat::Compact };
        Ok(SnapshotOptions { max_bytes: filter.limits.max_snapshot_bytes, filter, format, since_snapshot_id })
    }
    pub fn screenshot_options(&self, last: Option<u64>) -> Result<ScreenshotOptions, String> {
        let mut options = ScreenshotOptions::default();
        options.full_page = self.flag("full_page", false);
        options.som = self.flag("som", false);
        options.interactive_only = self.flag("interactive_only", true);
        options.contrast = self.flag("contrast", false);
        options.crop = match (self.string("target_ref"), self.string("css"), self.uint("snapshot_id")) {
            (Some(tag), None, id) if !options.full_page =>
                Some(ref_locator(tag, Some(id.or(last).ok_or("read a browser snapshot before using a ref")?))?),
            (None, Some(css), None) if !options.full_page => Some(AiLocator::Css { selector: css.into(), nth: 0 }),
            (None, None, None) => None,
            _ => return Err("provide a single crop or full_page".into()),
        };
        if let Some(n) = self.uint("max_pixels") { options.max_pixels = n.try_into().map_err(|_| "invalid max_pixels")?; }
        if let Some(n) = self.uint("max_bytes") { options.max_bytes = n.try_into().map_err(|_| "invalid max_bytes")?; }
        Ok(options)
    }
    pub fn wait(&self) -> Result<(WaitCondition, AiSettleOptions), String> {
        let defaults = AiSettleOptions::default();
        let options = AiSettleOptions {
            timeout_ms: self.uint("timeout_ms").unwrap_or(defaults.timeout_ms),
            quiet_ms: self.uint("quiet_ms").unwrap_or(defaults.quiet_ms),
            ignore_continuous_anims: self.flag("ignore_animations", true),
            ..defaults
        }.clamped();
        let condition = match self.string("condition").unwrap_or("settled") {
            "network_idle" => return Ok((WaitCondition::NetworkIdle, options)),
            "frame_committed" => return Ok((WaitCondition::FrameCommitted { after_rev: self.uint("after_rev").unwrap_or(0) }, options)),
            "settled" => AiWaitCondition::Settled,
            "load_complete" => AiWaitCondition::LoadComplete,
            "selector_visible" => AiWaitCondition::SelectorVisible { selector: self.required("selector")?.into() },
            "selector_hidden" => AiWaitCondition::SelectorHidden { selector: self.required("selector")?.into() },
            "role_name" => {
                AiWaitCondition::RoleName { role: self.role()?, name_contains: self.required("text")?.into() }
            }
            "text_present" => AiWaitCondition::TextPresent { text: self.required("text")?.into() },
            "url_contains" => AiWaitCondition::UrlContains { substring: self.required("text")?.into() },
            _ => return Err("unknown wait condition".into()),
        };
        Ok((WaitCondition::Page(condition), options))
    }
    pub fn actions(&self, tool: &str, last: Option<u64>) -> Result<Vec<AiBrowserAction>, String> {
        if tool == "act" { return Ok(vec![parse_action(&self.0, last)?]); }
        if !self.flag("stop_on_navigation", true) { return Err("batches cannot continue into another document".into()); }
        self.0.get("actions").and_then(Value::as_arr).ok_or("missing actions")?
            .iter().map(|v| {
                let action = parse_action(v, last)?;
                if matches!(action, AiBrowserAction::TypeText { target: None, .. } | AiBrowserAction::PressKey { target: None, .. }) {
                    return Err("give each keyboard action a target in a batch".into());
                }
                Ok(action)
            }).collect()
    }
    pub fn action(&self) -> Result<AiBrowserAction, String> {
        let nth = self.uint("nth").unwrap_or(0) as usize;
        let aria = self.role()?.is_some() || self.string("name").is_some() || self.string("name_contains").is_some();
        let loc = match (self.string("ref"), self.string("css"), aria) {
            (Some(tag), None, false) if self.uint("nth").is_none() => Some(ref_locator(tag, self.uint("snapshot_id"))?),
            (None, Some(css), false) if self.uint("snapshot_id").is_none() => {
                Some(AiLocator::Css { selector: css.into(), nth })
            }
            (None, None, true) if self.uint("snapshot_id").is_none() => Some(AiLocator::Aria {
                role: self.role()?,
                name: self.string("name").map(Into::into),
                name_contains: self.string("name_contains").map(Into::into),
                nth,
            }),
            (None, None, false) if self.uint("snapshot_id").is_none() && self.uint("nth").is_none() => None,
            _ => return Err("provide one locator (ref, CSS or role/name) with matching qualifiers".into()),
        };
        let target = || loc.clone().ok_or("the action requires a target");
        let text = || self.required("text").map(str::to_string);
        let submit = self.flag("submit", false);
        Ok(match self.required("action")? {
            "click" => AiBrowserAction::Click {
                target: target()?,
                button: self.uint("button").unwrap_or(0).try_into().map_err(|_| "invalid button")?,
            },
            "double_click" => AiBrowserAction::DoubleClick { target: target()? },
            "hover" => AiBrowserAction::Hover { target: target()? },
            "focus" => AiBrowserAction::Focus { target: target()? },
            "type_text" => AiBrowserAction::TypeText { target: loc, text: text()?, submit },
            "clear_and_fill" => AiBrowserAction::ClearAndFill { target: target()?, text: text()?, submit },
            "press_key" => AiBrowserAction::PressKey {
                target: loc,
                key: self.required("key")?.into(),
                code: self.string("code").map(Into::into),
                shift: self.flag("shift", false),
                ctrl: self.flag("ctrl", false),
                alt: self.flag("alt", false),
                meta: self.flag("meta", false),
            },
            "select_option" => {
                let (value, label, index) = (self.string("value"), self.string("label"), self.uint("index"));
                if [value.is_some(), label.is_some(), index.is_some()].into_iter().filter(|b| *b).count() != 1 {
                    return Err("select_option requires one of value, label or index".into());
                }
                AiBrowserAction::SelectOption {
                    target: target()?,
                    value: value.map(Into::into),
                    label: label.map(Into::into),
                    index: index.map(|i| i as usize),
                }
            }
            "set_checked" => AiBrowserAction::SetChecked {
                target: target()?,
                checked: self.0.get("checked").and_then(Value::as_bool).ok_or("missing checked")?,
            },
            "set_range" => AiBrowserAction::SetRangeValue {
                target: target()?,
                value: self.number("number").ok_or("missing number")?,
            },
            "scroll_by" => {
                let delta = |k| {
                    let n = self.number(k).unwrap_or(0.) as f32;
                    n.is_finite().then_some(n).ok_or("scroll delta out of range")
                };
                AiBrowserAction::ScrollBy { target: loc, dx: delta("dx")?, dy: delta("dy")? }
            }
            "scroll_into_view" => AiBrowserAction::ScrollIntoView {
                target: target()?,
                align: match self.string("align") {
                    Some("start") => AiScrollAlign::Start,
                    Some("center") => AiScrollAlign::Center,
                    Some("end") => AiScrollAlign::End,
                    _ => AiScrollAlign::Nearest,
                },
            },
            _ => return Err("unknown action".into()),
        })
    }
}

fn ref_locator(tag: &str, snapshot_id: Option<u64>) -> Result<AiLocator, String> {
    Ok(AiLocator::Ref { ref_id: WebA11yRef::parse_tag(tag).ok_or("invalid element ref")?, snapshot_id })
}

/// Context and confirmation prompts must never carry credentials, query strings or inline pages.
pub fn display_url(url: &str) -> String {
    let address = url.split(['?', '#']).next().unwrap_or("");
    match makepad_web_net::Url::parse(address) {
        Ok(parsed) if matches!(parsed.scheme(), "http" | "https" | "about") => {
            makepad_web_runtime::scrub_url_str(address, 512)
        }
        _ => String::new(),
    }
}

/// Where a control leads, for the person who is asked to allow it. Of an address `display_url` leaves
/// out, what it does: never the script, page or path it holds.
pub fn display_target(address: &str) -> String {
    let shown = display_url(address);
    if !shown.is_empty() || address.is_empty() { return shown; }
    let Ok(url) = makepad_web_net::Url::parse(address) else { return "an address that is not valid".into() };
    let scheme = makepad_web_runtime::sanitize_untrusted(url.scheme(), 32);
    let does = match url.scheme() {
        "mailto" | "tel" | "sms" => {
            // One word, so that it cannot read as part of the question.
            let to = makepad_web_runtime::sanitize_untrusted(url.path(), 128);
            return format!("{scheme}:{}", to.split_whitespace().collect::<String>());
        }
        "javascript" => "a script of the page",
        "data" | "blob" => "a document made by the page",
        "file" => "a file on this computer",
        _ => "another app",
    };
    format!("{scheme}: ({does})")
}

pub fn allowed_url(url: &str) -> bool {
    use makepad_web_net::{Host, Url};
    if url == "about:blank" {
        return true;
    }
    let Some(rest) = url.strip_prefix("http://").or_else(|| url.strip_prefix("https://")) else { return false };
    // The URL parser repairs missing authorities and drops empty userinfo. Reject both up front.
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') || url.chars().any(|c| c.is_whitespace() || c.is_control() || c == '\\') {
        return false;
    }
    // Use the engine's canonical host, including IDNA, percent escapes and non-decimal IPv4.
    let Ok(parsed) = Url::parse(url) else { return false };
    let public_v4 = |ip: std::net::Ipv4Addr| {
        !ip.is_private() && !ip.is_loopback() && !ip.is_link_local()
            && !matches!(ip.octets(), [0 | 224..=255, ..] | [100, 64..=127, ..] | [192, 0, 0, _] | [198, 18..=19, ..])
    };
    match parsed.host() {
        Some(Host::Domain(name)) => {
            let name = name.strip_suffix('.').unwrap_or(name);
            name.contains('.') && !name.split('.').any(str::is_empty)
                && !name.ends_with(".localhost") && !name.ends_with(".local") && !name.ends_with(".internal")
        }
        Some(Host::Ipv4(ip)) => public_v4(*ip),
        Some(Host::Ipv6(ip)) => {
            if let Some(v4) = ip.to_ipv4_mapped() {
                return public_v4(v4);
            }
            // Direct global unicast only. Exclude 6to4 and Teredo tunnels.
            matches!(ip.segments()[0], 0x2000..=0x3fff)
                && !matches!(ip.segments(), [0x2002, ..] | [0x2001, 0, ..])
        }
        None => false,
    }
}

pub fn integer(n: u64) -> Value {
    Value::Int(n as i64)
}
pub fn optional<T>(v: Option<T>, f: impl FnOnce(T) -> Value) -> Value {
    v.map_or(Value::Null, f)
}
pub fn tool_error(id: &str, e: &AiActionError) -> ToolResult {
    use AiActionError::*;
    let msg = crate::Tainted::text(&e.to_string()).marked();
    match e {
        CaptchaDetected { .. } | PermissionRequiresHuman { .. } | NotAuthorized { .. } => ToolResult::denied(id, msg),
        NavigationDisallowed { .. } => ToolResult::refused(id, msg),
        UnsupportedEngine { .. } => ToolResult::unavailable(id, msg),
        StaleElementRef { .. }
        | ElementNotFound { .. }
        | ElementDisabled { .. }
        | ElementNotEditable { .. }
        | ElementOccluded { .. }
        | InvalidLocator { .. }
        | InvalidArgument { .. } => ToolResult::failed(id, msg),
    }
}
pub fn ok(id: &str, data: Value, note: &str) -> ToolResult {
    ToolResult::ok(id, note, note).with_data(data.to_json())
}

/// Send only the requested representation. The MCP transport appends structured data to text.
pub fn snapshot_reply(id: &str, reply: &SiteReply, json: bool, scoped: bool, budget: Option<u64>) -> Option<(u64, ToolResult)> {
    let (snapshot, text) = match reply {
        SiteReply::A11yDiff(d) => (d.snapshot_id, if json { format_diff_json(d) } else { format_diff_compact(d) }),
        SiteReply::A11ySnapshot(s) => {
            let mut text = if json { format_snapshot_json(s) } else { format_snapshot_compact(s) };
            if let Some(cursor) = makepad_web_runtime::a11y::OptionCursor::from_snapshot(s).filter(|_| scoped) {
                if s.nodes[0].options.is_empty() {
                    return Some((s.snapshot_id, ToolResult::failed(id, "increase max_bytes or max_nodes to fit one option")));
                }
                if json {
                    text.pop();
                    text.push_str(&format!(",\"cursor\":{},\"truncated_options\":{}}}", s.snapshot_id, cursor.truncated_options));
                } else {
                    text.truncate(text.len() - 3);
                    text.push_str(&format!(" cursor={} truncated_options={}>>>", s.snapshot_id, cursor.truncated_options));
                }
            }
            (s.snapshot_id, text)
        }
        _ => return None,
    };
    if budget.is_some_and(|n| text.len() as u64 > n) {
        return Some((snapshot, ToolResult::failed(id, "increase max_bytes or narrow the snapshot root")));
    }
    Some((snapshot, ToolResult::ok(id, text, "page accessibility")))
}

pub fn network_json(e: &AiNetworkEntry) -> Value {
    obj(vec![
        ("id", integer(e.id)),
        ("url", s(display_url(&e.url))),
        ("method", s(sanitize_untrusted(&e.method, 64))),
        ("resource_kind", s(sanitize_untrusted(&e.resource_kind, 64))),
        ("status", optional(e.status, |n| integer(n.into()))),
        ("mime", s(sanitize_untrusted(&e.mime, 256))),
        ("bytes", integer(e.bytes as u64)),
        ("duration_ms", integer(e.duration_ms)),
        ("error", optional(e.error.as_deref(), |v| s(sanitize_untrusted(v, 1024)))),
    ])
}

pub fn console_json(seq: u64, level: u8, text: &str) -> Value {
    obj(vec![
        ("seq", integer(seq)),
        ("level", integer(level.into())),
        ("text", s(sanitize_untrusted(text, 2048))),
    ])
}

pub fn page_reply(id: &str, data: &Value) -> ToolResult {
    let title = data.get("title").and_then(Value::as_str).unwrap_or("");
    let url = data.get("url").and_then(Value::as_str).unwrap_or("");
    ToolResult::ok(id, format!("<<<UNTRUSTED_WEB_PAGE_DATA>>>\ntitle: {title}\nurl: {url}\n<<<END_UNTRUSTED_WEB_PAGE_DATA>>>"), "page")
        .with_data(data.to_json())
}

pub(crate) fn notices(notices: &[AiSecurityNotice], prefix: Option<u64>) -> Vec<Value> {
    notices
        .iter()
        .map(|n| match n {
            AiSecurityNotice::CaptchaDetected { kind, container_ref, message } => obj(vec![
                ("type", s("captcha_detected")),
                ("kind", s(kind.as_str())),
                ("container_ref", optional(*container_ref, |r| s(prefix.map_or_else(|| r.format_tag(), |f| format!("f{f}:e{}", r.0))))),
                ("message", s(message)),
            ]),
            AiSecurityNotice::PermissionPromptPending { prompt_id, kind, origin } => obj(vec![
                ("type", s("permission_prompt_pending")),
                ("prompt_id", integer(*prompt_id)),
                ("kind", s(kind.as_str())),
                ("origin", s(origin.as_str())),
            ]),
        })
        .collect()
}

pub fn page_json(p: &AiPageState) -> Value {
    let size = |v: wt::Size| obj(vec![("width", Value::F64(v.width.into())), ("height", Value::F64(v.height.into()))]);
    let permissions = p
        .pending_permissions
        .iter()
        .map(|q| {
            obj(vec![
                ("prompt_id", integer(q.prompt_id)),
                ("origin", s(display_url(&q.origin))),
                ("kind", s(q.kind.as_str())),
                ("message", s(crate::Tainted::text(&q.message).untrusted())),
            ])
        })
        .collect();
    obj(vec![
        ("untrusted_content", Value::Bool(true)),
        ("url", s(display_url(&p.url))),
        ("title", s(if p.title == p.url { display_url(&p.url) } else { sanitize_untrusted(&p.title, 256) })),
        ("loading", Value::Bool(p.loading)),
        ("ready_state", s(p.ready_state)),
        ("can_go_back", Value::Bool(p.can_go_back)),
        ("can_go_forward", Value::Bool(p.can_go_forward)),
        ("viewport", size(p.viewport)),
        ("content_size", size(p.content_size)),
        ("scroll", obj(vec![("x", Value::F64(p.scroll.x.into())), ("y", Value::F64(p.scroll.y.into()))])),
        ("doc_id", integer(p.doc_id)),
        ("dom_generation", integer(p.dom_generation)),
        ("active_element_ref", optional(p.active_element_ref, |r| s(r.format_tag()))),
        ("active_element_role", optional(p.active_element_role, |r| s(r.as_str()))),
        ("dom_nodes", integer(p.dom_nodes as u64)),
        ("layout_boxes", integer(p.layout_boxes as u64)),
        ("js_errors", integer(p.js_errors as u64)),
        ("inflight_network", integer(p.inflight_network as u64)),
        ("pending_permissions", Value::Arr(permissions)),
        ("security_notices", Value::Arr(notices(&p.security_notices, None))),
    ])
}

pub fn parse_action(v: &Value, last: Option<u64>) -> Result<AiBrowserAction, String> {
    let mut args = Args(v.clone(), None);
    if args.string("ref").is_some() && args.uint("snapshot_id").is_none() {
        let snapshot = last.ok_or("read a browser snapshot before using a ref")?;
        if let Value::Obj(fields) = &mut args.0 {
            fields.push(("snapshot_id".into(), integer(snapshot)));
        }
    }
    args.action()
}

pub fn tail_reply(id: &str, entries: Vec<Value>, kind: &str) -> ToolResult {
    let data = obj(vec![("untrusted_content", Value::Bool(true)), ("entries", Value::Arr(entries))]).to_json();
    ToolResult::ok(
        id,
        format!("<<<UNTRUSTED_WEB_PAGE_DATA source={kind}>>>\n{data}\n<<<END_UNTRUSTED_WEB_PAGE_DATA>>>"),
        kind,
    )
    .with_data(data)
}

/// Returns true only if it is safe to move to the next authorized item.
pub(crate) fn note(batch: &mut AiBatchResult, index: usize, outcome: Result<AiActionResult, AiActionError>, stop_on_error: bool) -> bool {
    use AiActionError::*;
    // A caller may skip ordinary interaction errors, never a changed authority or target.
    let skip = !stop_on_error && matches!(outcome,
        Err(ElementDisabled { .. } | ElementNotEditable { .. } | ElementOccluded { .. } | InvalidArgument { .. }));
    batch.completed += usize::from(outcome.is_ok());
    batch.navigated |= outcome.as_ref().is_ok_and(|done| done.navigated);
    let proceed = !batch.navigated && (outcome.is_ok() || skip);
    batch.results.push(AiBatchItemResult { index, outcome });
    proceed
}

pub struct Run<T> {
    pub tool: String,
    pub args: Args,
    pub target: T,
    pub grants: std::iter::Enumerate<std::vec::IntoIter<Grant>>,
    pub batch: AiBatchResult,
    pub start: Instant,
}

impl<T> Run<T> {
    pub fn new(tool: String, args: Args, target: T, grants: Vec<Grant>) -> Self {
        Self { tool, args, target, grants: grants.into_iter().enumerate(), start: Instant::now(),
            batch: AiBatchResult { results: Vec::new(), completed: 0, stopped_early: false, navigated: false, diff: None } }
    }

    pub fn note(&mut self, index: usize, outcome: Result<AiActionResult, AiActionError>) -> bool {
        let proceed = note(&mut self.batch, index, outcome, self.args.flag("stop_on_error", true));
        self.batch.stopped_early = !proceed && self.grants.len() > 0;
        proceed
    }

    pub fn single(&self) -> bool { self.tool == "act" }
}

pub struct Effects {
    pub target: Value,
    pub before_url: String,
    pub after_url: String,
    pub navigated: bool,
    pub console: Vec<Value>,
    pub network: Vec<Value>,
    pub opened: Vec<u64>,
    pub prompts: Vec<Value>,
    pub downloads: Vec<u64>,
    pub elapsed_ms: u64,
}

impl Effects {
    fn attach(self, data: &mut Value) {
        let Value::Obj(fields) = data else { return };
        fields.retain(|(k, _)| k != "navigated");
        fields.extend([
            ("untrusted_content".into(), Value::Bool(true)),
            ("target".into(), self.target),
            ("before_url".into(), s(display_url(&self.before_url))),
            ("after_url".into(), s(display_url(&self.after_url))),
            ("navigated".into(), Value::Bool(self.navigated)),
            ("console_delta".into(), Value::Arr(self.console)),
            ("network_delta".into(), Value::Arr(self.network)),
            ("opened_tabs".into(), Value::Arr(self.opened.into_iter().map(integer).collect())),
            ("pending_prompts".into(), Value::Arr(self.prompts)),
            ("downloads".into(), Value::Arr(self.downloads.into_iter().map(integer).collect())),
            ("elapsed_ms".into(), integer(self.elapsed_ms)),
        ]);
    }
}

fn with_diff(data: Value, diff: Option<&WebA11yDiff>, key: &str) -> String {
    let mut json = data.to_json();
    if let Some(diff) = diff {
        json.pop();
        json.push_str(&format!(",\"{key}\":"));
        json.push_str(&format_diff_json(diff));
        json.push('}');
    }
    json
}

pub fn effect_reply(id: &str, bundle: &crate::ActionEffectBundle, single: bool) -> ToolResult {
    use crate::{ActionOutcome, SanitizedNetEntry};
    let t = &bundle.target;
    let effects = Effects {
        target: obj(vec![("context_id", integer(t.context_id.0)), ("tab_id", integer(t.tab_id.0)),
            ("frame_id", integer(t.frame_id.0)), ("doc_incarnation", integer(t.doc_incarnation.0))]),
        before_url: bundle.before_url.untrusted().clone(),
        after_url: bundle.after_url.untrusted().clone(),
        navigated: bundle.navigated,
        console: bundle.console_delta.iter().map(|e| obj(vec![
            ("level", integer(e.level.into())), ("text", s(e.message.untrusted())),
        ])).collect(),
        network: bundle.network_delta.iter().map(|e| match e {
            SanitizedNetEntry::Navigation(url) => obj(vec![("navigation", s(display_url(url.untrusted())))]),
            SanitizedNetEntry::Inflight(n) => obj(vec![("inflight", integer(*n as u64))]),
            SanitizedNetEntry::LoadFinished => obj(vec![("load_finished", Value::Bool(true))]),
        }).collect(),
        opened: bundle.opened_tabs.iter().map(|t| t.0).collect(),
        prompts: bundle.pending_prompts.iter().map(|p| obj(vec![
            ("prompt_id", integer(p.id)), ("kind", s(p.kind.as_str())), ("origin", s(p.origin.untrusted())),
        ])).collect(),
        downloads: bundle.downloads.clone(),
        elapsed_ms: bundle.elapsed_ms,
    };
    match &bundle.outcome {
        ActionOutcome::WebMcp(outcome) => webmcp_reply(id, outcome, effects, bundle.dom_diff.as_ref()),
        ActionOutcome::Batch(batch) => actions_reply(id, batch, single, Some(effects), bundle.dom_diff.as_ref(), "dom_diff"),
        ActionOutcome::Navigated | ActionOutcome::History(_) => navigation_reply(id, effects, bundle.dom_diff.as_ref()),
    }
}

pub fn webmcp_list_reply(id: &str, ctx: ContextId, tab: TabId, tools: Vec<crate::webmcp::WebMcpTool>) -> ToolResult {
    let tools = tools.into_iter().filter_map(|tool| {
        let d = tool.descriptor;
        let schema = json::parse_depth(d.input_schema_json.as_bytes(), 16).ok()?;
        Some(obj(vec![
            ("name", s(d.name)), ("description", s(d.description)), ("inputSchema", schema),
            ("origin", s(d.origin)), ("frame_id", integer(d.frame_id)), ("doc_incarnation", integer(d.doc_incarnation)),
            ("effective_risk", s(format!("{:?}", tool.effective_risk))),
        ]))
    }).collect();
    ok(id, obj(vec![("untrusted_content", Value::Bool(true)), ("context_id", integer(ctx.0)),
        ("tab_id", integer(tab.0)), ("tools", Value::Arr(tools))]), "WebMCP tools")
}

pub fn webmcp_reply(id: &str, outcome: &wt::webmcp::WebMcpOutcome, effects: Effects, diff: Option<&WebA11yDiff>) -> ToolResult {
    use wt::webmcp::WebMcpOutcome;
    let (reply, mut data) = match outcome {
        WebMcpOutcome::Ok { result_json, truncated } => {
            let Ok(value) = json::parse_depth(result_json.as_bytes(), json::TOOL_JSON_DEPTH) else {
                return ToolResult::failed(id, "invalid WebMCP result");
            };
            (ToolResult::ok(id, "WebMCP tool completed", "WebMCP tool completed"),
                obj(vec![("outcome", s("ok")), ("tool_output", value), ("truncated", Value::Bool(*truncated))]))
        }
        WebMcpOutcome::UserInteractionRequired { reason } => (ToolResult::denied(id, "User interaction required"),
            obj(vec![("outcome", s("UserInteractionRequired")), ("reason", s(reason))])),
        WebMcpOutcome::Error { code, message } => (ToolResult::failed(id, format!("WebMCP {code:?}")),
            obj(vec![("outcome", s(format!("{code:?}"))), ("message", s(message))])),
    };
    effects.attach(&mut data);
    reply.with_data(with_diff(data, diff, "dom_diff"))
}

pub fn navigation_reply(id: &str, effects: Effects, diff: Option<&WebA11yDiff>) -> ToolResult {
    let mut data = obj(vec![("outcome", s("ok"))]);
    effects.attach(&mut data);
    ToolResult::ok(id, "navigation requested", "navigation requested").with_data(with_diff(data, diff, "dom_diff"))
}

pub fn batch_reply(id: &str, batch: &AiBatchResult, single: bool, effects: Option<Effects>) -> ToolResult {
    actions_reply(id, batch, single, effects, batch.diff.as_ref(), "diff")
}

fn actions_reply(id: &str, batch: &AiBatchResult, single: bool, effects: Option<Effects>, diff: Option<&WebA11yDiff>, key: &str) -> ToolResult {
    let items = batch
        .results
        .iter()
        .map(|item| match &item.outcome {
            Ok(a) => obj(vec![
                ("index", integer(item.index as u64)),
                ("outcome", s("ok")),
                ("action", s(a.action)),
                ("target_ref", optional(a.target_ref, |r| s(r.format_tag()))),
                ("navigated", Value::Bool(a.navigated)),
                ("dom_generation_before", integer(a.dom_generation_before)),
                ("dom_generation_after", integer(a.dom_generation_after)),
                ("summary", s(crate::Tainted::text(&a.summary).untrusted())),
            ]),
            Err(e) => obj(vec![
                ("index", integer(item.index as u64)),
                ("outcome", s(tool_error(id, e).outcome.slug())),
                ("error", s(crate::Tainted::text(&e.to_string()).untrusted())),
            ]),
        })
        .collect::<Vec<_>>();
    let mut data = if single {
        let Some(item) = items.into_iter().next() else { return ToolResult::failed(id, "missing action outcome") };
        item
    } else {
        obj(vec![
            ("results", Value::Arr(items)),
            ("completed", integer(batch.completed as u64)),
            ("navigated", Value::Bool(batch.navigated)),
            ("stopped_early", Value::Bool(batch.stopped_early)),
        ])
    };
    if let Some(effects) = effects { effects.attach(&mut data); }
    let json = with_diff(data, diff, key);
    let errors = || batch.results.iter().filter_map(|r| r.outcome.as_ref().err());
    let error = errors()
        .find(|e| matches!(e, AiActionError::CaptchaDetected { .. } | AiActionError::PermissionRequiresHuman { .. }))
        .or_else(|| errors().next());
    if let Some(e) = error {
        tool_error(id, e).with_data(json)
    } else {
        let summary = batch.results.first().filter(|_| single).and_then(|r| r.outcome.as_ref().ok())
            .map_or_else(|| "actions completed".to_owned(), |a| crate::Tainted::text(&a.summary).marked());
        ToolResult::ok(id, summary, "actions completed").with_data(json)
    }
}

pub fn cli_call(cmd: &str, args: &[(String, String)]) -> Result<ServiceCall, String> {
    let op = args.iter().find(|(k, _)| k == "op").map(|(_, v)| v.as_str());
    let tool = match cmd {
        "browser_state" => "page",
        "browser_tabs" => "tabs",
        "browser_snapshot" => "snapshot",
        "browser_console" => "console_tail",
        "browser_network" => "network_tail",
        "browser_act" => "act",
        "browser_som" => "som_overlay",
        "browser_nav" => match op {
            Some("go") => "navigate",
            Some("new_tab" | "switch_tab" | "close_tab") => op.unwrap(),
            Some("back" | "forward" | "reload" | "stop") => "history",
            _ => return Err("unknown navigation op".into()),
        },
        _ => return Err("unknown browser command".into()),
    };
    let boolean = |s: &str| match s {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        _ => Err("expected boolean"),
    };
    let mut fields = Vec::new();
    for (key, value) in args {
        let (key, value) = match (tool, key.as_str()) {
            ("act", "op") => (
                "action",
                match value.as_str() {
                    "fill" => "clear_and_fill",
                    "type" => "type_text",
                    "key" => "press_key",
                    "select" => "select_option",
                    "check" => "set_checked",
                    "scroll" => "scroll_into_view",
                    other => other,
                },
            ),
            ("navigate" | "new_tab" | "close_tab" | "switch_tab", "op") => continue,
            ("snapshot", "compact") => ("format", if boolean(value)? { "compact" } else { "json" }),
            ("snapshot", "interactive") => ("interactive_only", value.as_str()),
            ("snapshot", "viewport") => ("viewport_only", value.as_str()),
            ("snapshot", "since") => ("since_snapshot_id", value.as_str()),
            ("console_tail", "since") => ("since_seq", value.as_str()),
            ("network_tail", "since") => ("since_id", value.as_str()),
            ("network_tail", "errors") => ("only_errors", value.as_str()),
            ("som_overlay", "on") => ("enabled", value.as_str()),
            ("close_tab" | "switch_tab", "tab") => ("tab_id", value.as_str()),
            (_, other) => (other, value.as_str()),
        };
        if tool == "navigate" && key == "wait_settled" {
            return Err("use app/1 for asynchronous navigation".into());
        }
        let v = match field_kind(tool, key).ok_or_else(|| format!("unknown argument `{key}`"))? {
            "bool" => Value::Bool(boolean(value)?),
            "uint" => Value::Int(value.parse().map_err(|_| "expected integer")?),
            "num" => Value::F64(value.parse().map_err(|_| "expected number")?),
            _ => s(value),
        };
        fields.push((key.into(), v));
    }
    Ok(ServiceCall {
        call_id: String::new(),
        tool: tool.into(),
        args: Value::Obj(fields).to_json(),
        caller: None,
        origin: makepad_ai_services::CallOrigin::Remote,
    })
}

/// Nonblocking counterpart to AgentEngine::wait. The adapter supplies a page revision
/// on site events and schedules the earliest outstanding quiet or timeout deadline.
pub struct Wait<T, U = ()> {
    pub id: String,
    pub tab: T,
    pub condition: WaitCondition,
    pub options: AiSettleOptions,
    pub serial: u64,
    pub asking: bool,
    pub matched: bool,
    pub continuation: Option<U>,
    revision: Option<(u64, u64)>,
    start: Instant,
    observed: Option<Instant>,
    quiet: Option<(u64, Instant)>,
    sample: Option<(bool, AiSettleStatus)>,
}

impl<T, U> Wait<T, U> {
    pub fn new(id: &str, tab: T, serial: u64, condition: WaitCondition, options: AiSettleOptions) -> Self {
        Self { id: id.into(), tab, serial, condition, options, start: Instant::now(), quiet: None,
            revision: None, observed: None, asking: false, matched: false, sample: None, continuation: None }
    }

    pub fn deadline(&self) -> Instant {
        let timeout = self.start + Duration::from_millis(self.options.timeout_ms);
        if self.asking { return timeout; }
        self.quiet.map_or(timeout, |(_, at)| at.min(timeout))
    }

    pub fn begin(&mut self, revision: (u64, u64)) -> bool {
        let verify = self.quiet.is_some_and(|(_, at)| self.observed.is_some_and(|seen| seen < at) && Instant::now() >= at);
        if self.asking || (self.revision == Some(revision) && !verify) {
            return false;
        }
        self.revision = Some(revision);
        self.asking = true;
        self.matched = false;
        true
    }

    pub fn observe(&mut self, status: AiSettleStatus, frame: Option<u64>) {
        self.asking = false;
        let matched = match self.condition {
            WaitCondition::Page(_) => self.matched,
            WaitCondition::FrameCommitted { after_rev } => frame.is_some_and(|rev| rev > after_rev),
            WaitCondition::NetworkIdle => !status.loading && status.inflight_fetches == 0
                && status.inflight_xhrs == 0 && status.inflight_subresources == 0,
        };
        if !matched || self.quiet.is_some_and(|(generation, _)| generation != status.dom_generation) {
            self.quiet = None;
        }
        let now = Instant::now();
        if matched {
            self.quiet.get_or_insert((status.dom_generation, now + Duration::from_millis(self.options.quiet_ms)));
        }
        self.observed = Some(now);
        self.sample = Some((matched, status));
    }

    pub fn result(&self, now: Instant) -> Option<ToolResult> {
        let options = self.options;
        let elapsed = now.duration_since(self.start);
        let Some((matched, status)) = self.sample else {
            return (elapsed >= Duration::from_millis(options.timeout_ms))
                .then(|| ToolResult::unavailable(&self.id, "the page did not answer in time"));
        };
        if !self.asking && matched && self.quiet.is_some_and(|(_, deadline)| self.observed.is_some_and(|seen| seen >= deadline)) {
            return Some(ok(
                &self.id,
                obj(vec![
                    ("matched", Value::Bool(true)),
                    ("elapsed_ms", integer(elapsed.as_millis() as u64)),
                    ("settled", Value::Bool(status.is_quiet(options.ignore_continuous_anims))),
                ]),
                "condition matched",
            ));
        }
        if elapsed < Duration::from_millis(options.timeout_ms) {
            return None;
        }
        let mut blockers = Vec::new();
        if !matched {
            blockers.push(s("condition pending"));
        }
        if status.loading || !status.ready_state_complete {
            blockers.push(s("document loading"));
        }
        if status.inflight_fetches + status.inflight_xhrs + status.inflight_subresources != 0 {
            blockers.push(s("network requests pending"));
        }
        if status.dirty_pipeline || status.smooth_scroll_active || status.pending_observers {
            blockers.push(s("page updates pending"));
        }
        if !options.ignore_continuous_anims && status.pending_raf {
            blockers.push(s("animation pending"));
        }
        if blockers.is_empty() {
            blockers.push(s("quiet interval pending"));
        }
        let data = obj(vec![
            ("matched", Value::Bool(false)),
            ("blockers", Value::Arr(blockers)),
            ("elapsed_ms", integer(elapsed.as_millis() as u64)),
        ]);
        Some(ToolResult::timed_out(&self.id, &data.to_json()).with_data(data.to_json()))
    }
}

/// What the page found an action would reach, or why it cannot run.
pub type Grant = Result<AiActionGrant, AiActionError>;

pub fn action_description(action: &Value) -> String {
    // Text, keys and option values can be credentials. Only show the locator and operation.
    let fields = ["action", "ref", "snapshot_id", "css", "role", "name", "name_contains", "nth",
        "submit", "button", "checked", "index", "ctrl", "alt", "shift", "meta"];
    let row = obj(fields.iter().filter_map(|&k| action.get(k).map(|v| (k, v.clone()))).collect());
    sanitize_untrusted(&row.to_json(), 512)
}

/// The control an action was found to reach. Its words are the page's, so they come quoted, and
/// like the action's own they never include what is typed or picked.
pub fn grant_description(grant: &Grant) -> String {
    let grant = match grant {
        Ok(grant) => grant,
        Err(error) => return format!("will not run: {}", sanitize_untrusted(&error.to_string(), 256)),
    };
    let Some(target) = &grant.target else { return "the page".into() };
    let mut text = format!("{} {}", target.role.as_str(), s(sanitize_untrusted(&target.name, 128)).to_json());
    let value_only = matches!(grant.action, AiBrowserAction::SelectOption { .. }) && target.leads_to.starts_with("option ");
    if !target.leads_to.is_empty() && !value_only {
        text += &format!(" to {}", display_target(&target.leads_to));
    }
    text
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct PixelRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}
impl PixelRect {
    fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }
    fn overlap(self, b: Self) -> i32 {
        ((self.x + self.w).min(b.x + b.w) - self.x.max(b.x)).max(0)
            * ((self.y + self.h).min(b.y + b.h) - self.y.max(b.y)).max(0)
    }
    fn json(self) -> Value {
        Value::Arr([self.x, self.y, self.w, self.h].into_iter().map(|n| Value::Int(n.into())).collect())
    }
}
pub struct Badge {
    pub pill: PixelRect,
    target: PixelRect,
    tag: String,
    role: WebA11yRole,
}

pub fn place_badges(snapshot: &WebA11ySnapshot, width: u32, height: u32, interactive: bool) -> Vec<Badge> {
    let mut placed = Vec::new();
    append_badges(&mut placed, snapshot, width, height, interactive, None);
    placed
}

/// All marks share one coordinate space, including projected frame snapshots.
pub fn append_badges(placed: &mut Vec<Badge>, snapshot: &WebA11ySnapshot, width: u32, height: u32,
    interactive: bool, prefix: Option<u64>) {
    if width == 0 || height == 0 || !snapshot.viewport.width.is_finite() || !snapshot.viewport.height.is_finite()
        || snapshot.viewport.width <= 0. || snapshot.viewport.height <= 0. { return; }
    let (w, h) = (width as i32, height as i32);
    let scale_x = width as f32 / snapshot.viewport.width;
    let scale_y = height as f32 / snapshot.viewport.height;
    let prefix = prefix.map_or_else(String::new, |frame| format!("f{frame}:"));
    // At most a one-cell radius can overlap a pill, even for the longest frame ref.
    let max_w = 6 * format!("f{}:e{}", u64::MAX, u32::MAX).len() as i32 + 5;
    let bh = 11.min(h);
    let cell = |r: PixelRect| (r.x / max_w, r.y / bh);
    let mut grid = std::collections::HashMap::<_, Vec<PixelRect>>::new();
    for badge in placed.iter() { grid.entry(cell(badge.pill)).or_default().push(badge.pill); }
    for n in &snapshot.nodes {
        let Some(id) = n.ref_id else { continue };
        if !n.states.contains(WebA11yStates::IN_VIEWPORT) || n.states.contains(WebA11yStates::OCCLUDED) {
            continue;
        }
        if interactive
            && !n.role.is_interactive()
            && !n.states.contains(WebA11yStates::CLICKABLE)
            && !n.states.contains(WebA11yStates::FOCUSABLE)
        {
            continue;
        }
        let b = n.clipped_bounds;
        let x = (b.x * scale_x).floor().clamp(0., w as f32) as i32;
        let y = (b.y * scale_y).floor().clamp(0., h as f32) as i32;
        let right = ((b.x + b.width) * scale_x).ceil().clamp(0., w as f32) as i32;
        let bottom = ((b.y + b.height) * scale_y).ceil().clamp(0., h as f32) as i32;
        if x >= right || y >= bottom {
            continue;
        }
        let tag = format!("{prefix}e{}", id.0);
        let bw = (tag.len() as i32 * 6 + 5).min(w);
        let mut best = PixelRect::new(x, y, bw, bh);
        let mut min_area = i64::MAX;
        let mut consider = |px: i32, py: i32| {
            let r = PixelRect::new(px.clamp(0, w - bw), py.clamp(0, h - bh), bw, bh);
            let (x, y) = cell(r);
            let mut area = 0i64;
            for cy in y-1..=y+1 {
                for cx in x-1..=x+1 {
                    if let Some(neighbors) = grid.get(&(cx, cy)) {
                        area += neighbors.iter().map(|b| i64::from(r.overlap(*b))).sum::<i64>();
                    }
                }
            }
            if area < min_area {
                best = r;
                min_area = area;
            }
            area == 0
        };
        let candidates = [
            (x, y - bh),
            (x + 1, y + 1),
            (right - bw, y - bh),
            (x, bottom),
            (x - bw - 2, (bottom + y - bh) / 2),
            (right + 2, (bottom + y - bh) / 2),
            (x + bw + 2, y),
            (x - bw - 2, y),
            (x, y + bh + 2),
            (x, y - bh - 2),
        ];
        candidates.into_iter().any(|(px, py)| consider(px, py));
        grid.entry(cell(best)).or_default().push(best);
        placed.push(Badge { pill: best, target: PixelRect::new(x, y, right - x, bottom - y), tag, role: n.role });
    }
}

const FONT: [[u8; 7]; 13] = [
    [14, 17, 19, 21, 25, 17, 14],
    [4, 12, 4, 4, 4, 4, 14],
    [14, 17, 1, 2, 4, 8, 31],
    [30, 1, 1, 14, 1, 1, 30],
    [2, 6, 10, 18, 31, 2, 2],
    [31, 16, 16, 30, 1, 1, 30],
    [6, 8, 16, 30, 17, 17, 14],
    [31, 1, 2, 4, 8, 8, 8],
    [14, 17, 17, 14, 17, 17, 14],
    [14, 17, 17, 15, 1, 2, 12],
    [0, 0, 14, 17, 31, 16, 14],
    [6, 8, 8, 30, 8, 8, 8],
    [0, 0, 4, 0, 4, 0, 0],
];
impl Badge {
    pub fn paint(&self, mut fill: impl FnMut(PixelRect, [u8; 4])) {
        let color = match self.role {
            WebA11yRole::Button | WebA11yRole::Link => [217, 48, 37, 255],
            WebA11yRole::CheckBox | WebA11yRole::Radio | WebA11yRole::ComboBox | WebA11yRole::ListBox => {
                [24, 128, 56, 255]
            }
            r if r.is_text_input() => [26, 115, 232, 255],
            _ => [142, 36, 170, 255],
        };
        let PixelRect { x, y, w, h } = self.target;
        let line = [color[0], color[1], color[2], 168];
        for (x, y, w, h) in [(x, y, w, 1), (x, y + h - 1, w, 1), (x, y, 1, h), (x + w - 1, y, 1, h)] {
            fill(PixelRect::new(x, y, w, h), line);
        }
        let p = self.pill;
        fill(p, [27, 27, 27, 255]);
        if p.w > 2 && p.h > 2 { fill(PixelRect::new(p.x + 1, p.y + 1, p.w - 2, p.h - 2), color); }
        for (i, c) in self.tag.bytes().enumerate() {
            let glyph = FONT[match c { b'e' => 10, b'f' => 11, b':' => 12, _ => (c - b'0') as usize }];
            for (row, bits) in glyph.into_iter().enumerate() {
                for col in 0..5 {
                    let x = p.x + 3 + i as i32 * 6 + col;
                    let y = p.y + 2 + row as i32;
                    if bits & (16 >> col) != 0 && x < p.x + p.w && y < p.y + p.h {
                        fill(PixelRect::new(x, y, 1, 1), [255; 4]);
                    }
                }
            }
        }
    }
}

pub fn paint_badges(img: &mut RgbaPicture, badges: &[Badge]) {
    for badge in badges {
        badge.paint(|r, c| {
            for y in r.y..r.y + r.h {
                for x in r.x..r.x + r.w {
                    let i = (y as usize * img.width as usize + x as usize) * 4;
                    for k in 0..3 {
                        img.rgba[i + k] = ((u32::from(c[k]) * u32::from(c[3])
                            + u32::from(img.rgba[i + k]) * (255 - u32::from(c[3])))
                            / 255) as u8;
                    }
                    img.rgba[i + 3] = 255;
                }
            }
        });
    }
}

pub fn encode_som_png(
    picture: RgbaPicture,
    snap: &WebA11ySnapshot,
    som: bool,
    interactive: bool,
) -> Result<(Vec<u8>, Value), String> {
    let png = fit_pictures(&[(picture, [1, 1])], MAX_RESULT_IMAGE_BYTES, 1600, |_, img, _| {
        if !som {
            return;
        }
        paint_badges(img, &place_badges(snap, img.width, img.height, interactive));
    });
    let (png, [w, h]) = png?.remove(0);
    // fit_pictures may have tried a different size last. Recompute the legend at the chosen size.
    let marks = if som { place_badges(snap, w, h, interactive) } else { Vec::new() };
    let legend = marks
        .iter()
        .map(|m| {
            obj(vec![
                ("ref", s(format!("@{}", m.tag))),
                ("role", s(m.role.as_str())),
                ("bounds", m.target.json()),
                ("badge", m.pill.json()),
            ])
        })
        .collect();
    let data = obj(vec![
        ("width", Value::Int(w.into())),
        ("height", Value::Int(h.into())),
        ("snapshot_id", Value::Int(snap.snapshot_id as i64)),
        ("doc_id", Value::Int(snap.doc_id as i64)),
        ("legend", Value::Arr(legend)),
    ]);
    Ok((png, data))
}
