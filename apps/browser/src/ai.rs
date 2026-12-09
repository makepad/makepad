//! The browser's closed tool vocabulary, shared by app/1 and the CLI.
#![forbid(unsafe_code)]

use makepad_ai_services::wire::{Risk, ServiceCall, ServiceManifest, ToolDef, ToolResult};
use makepad_strict_json::{self as json, obj, s, Value};
use makepad_web_renderer::wt::{self, *};
use makepad_web_runtime::format_diff_json;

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
    tool!("page", "Read the active page title, URL and navigation state.", Read, ""),
    tool!("tabs", "List browser tabs with their stable IDs and active status.", Read, ""),
    tool!("navigate", "Navigate the active tab to HTTP(S) or about:blank.", Act, "url:str wait_settled:bool timeout_ms:uint", "url"),
    tool!("new_tab", "Open a browser tab, optionally in the background.", Act, "url:str activate:bool", "url"),
    tool!("switch_tab", "Activate a tab by ID or zero-based index.", Act, "tab_id:uint index:uint"),
    tool!("close_tab", "Close a tab by ID, defaulting to the active tab.", Act, "tab_id:uint"),
    tool!("history", "Move through history, reload or stop loading.", Act, "op:back|forward|reload|stop", "op"),
    tool!("snapshot", "Read accessible page content and element references, or changes since a snapshot.", Read,
        "format:compact|json diff:bool since_snapshot_id:uint interactive_only:bool viewport_only:bool max_nodes:uint max_bytes:uint root_ref:str root_css:str"),
    tool!("act", "Perform one semantic action using a snapshot ref, CSS selector or accessible role and name.", Act, ACTIONS, "action"),
    tool!("batch", "Run up to 64 semantic actions in order on the active tab.", Act,
        "actions:actions stop_on_error:bool stop_on_navigation:bool return_diff:bool", "actions"),
    tool!("wait", "Wait for a page condition and quiet interval.", Read,
        "condition:settled|load_complete|selector_visible|selector_hidden|role_name|text_present|url_contains selector:str role:str text:str timeout_ms:uint quiet_ms:uint ignore_animations:bool"),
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
                    ("maxItems", Value::Int(64)),
                    ("items", schema(ACTIONS, &["action"])),
                ]),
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

pub fn manifest() -> ServiceManifest {
    TOOLS.iter().fold(
        ServiceManifest::new(
            "browser",
            "Browser",
            "Read and operate tabs and the accessible page in the live browser.",
        ),
        |manifest, spec| {
            manifest.with_tool(ToolDef::new(
                spec.name,
                spec.description,
                schema(spec.fields, spec.required).to_json(),
                spec.risk,
            ))
        },
    )
}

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

pub struct Args(pub Value);
impl Args {
    pub fn parse(call: &ServiceCall) -> Result<Self, ToolResult> {
        let fail = |e| ToolResult::refused(&call.call_id, e);
        let spec = TOOLS
            .iter()
            .find(|spec| spec.name == call.tool)
            .ok_or_else(|| fail(format!("unknown browser tool `{}`", call.tool)))?;
        let args = json::parse(call.args.as_bytes()).map_err(|e| fail(e.into()))?;
        validate(&args, spec.fields, spec.required).map_err(fail)?;
        Ok(Self(args))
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
            filter.limits.max_nodes = n as usize;
        }
        if let Some(n) = self.uint("max_bytes") {
            filter.limits.max_snapshot_bytes = n as usize;
        }
        Ok(filter)
    }
    pub fn wait(&self) -> Result<(AiWaitCondition, AiSettleOptions), String> {
        let condition = match self.string("condition").unwrap_or("settled") {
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
        let defaults = AiSettleOptions::default();
        Ok((
            condition,
            AiSettleOptions {
                timeout_ms: self.uint("timeout_ms").unwrap_or(defaults.timeout_ms),
                quiet_ms: self.uint("quiet_ms").unwrap_or(defaults.quiet_ms),
                ignore_continuous_anims: self.flag("ignore_animations", true),
                ..defaults
            }
            .clamped(),
        ))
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

pub fn allowed_url(url: &str) -> bool {
    url == "about:blank"
        || (!url.chars().any(|c| c.is_whitespace() || c.is_control() || c == '\\')
            && url
                .strip_prefix("http://")
                .or_else(|| url.strip_prefix("https://"))
                .is_some_and(|rest| !rest.split(['/', '?', '#']).next().unwrap_or("").is_empty()))
}

pub(super) fn integer(n: u64) -> Value {
    Value::Int(n as i64)
}
pub(super) fn optional<T>(v: Option<T>, f: impl FnOnce(T) -> Value) -> Value {
    v.map_or(Value::Null, f)
}
pub(super) fn tool_error(id: &str, e: &AiActionError) -> ToolResult {
    use AiActionError::*;
    let msg = e.to_string();
    match e {
        CaptchaDetected { .. } | PermissionRequiresHuman { .. } => ToolResult::denied(id, msg),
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
pub(super) fn ok(id: &str, data: Value, note: &str) -> ToolResult {
    let json = data.to_json();
    ToolResult::ok(id, &json, note).with_data(json)
}

pub(super) fn page_json(p: &AiPageState) -> Value {
    let size = |v: wt::Size| obj(vec![("width", Value::F64(v.width.into())), ("height", Value::F64(v.height.into()))]);
    let permissions = p
        .pending_permissions
        .iter()
        .map(|q| {
            obj(vec![
                ("prompt_id", integer(q.prompt_id)),
                ("origin", s(&q.origin)),
                ("kind", s(q.kind.as_str())),
                ("message", s(&q.message)),
            ])
        })
        .collect();
    let notices = p
        .security_notices
        .iter()
        .map(|n| match n {
            AiSecurityNotice::CaptchaDetected { kind, container_ref, message } => obj(vec![
                ("type", s("captcha_detected")),
                ("kind", s(kind)),
                ("container_ref", optional(*container_ref, |r| s(r.format_tag()))),
                ("message", s(message)),
            ]),
            AiSecurityNotice::PermissionPromptPending { prompt_id, kind, origin } => obj(vec![
                ("type", s("permission_prompt_pending")),
                ("prompt_id", integer(*prompt_id)),
                ("kind", s(kind.as_str())),
                ("origin", s(origin)),
            ]),
        })
        .collect();
    obj(vec![
        ("untrusted_content", Value::Bool(true)),
        ("url", s(&p.url)),
        ("title", s(&p.title)),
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
        ("security_notices", Value::Arr(notices)),
    ])
}

pub(super) fn parse_action(v: &Value, last: Option<u64>) -> Result<AiBrowserAction, String> {
    let mut args = Args(v.clone());
    if let Some(snapshot) = last.filter(|_| args.string("ref").is_some() && args.uint("snapshot_id").is_none()) {
        if let Value::Obj(fields) = &mut args.0 {
            fields.push(("snapshot_id".into(), integer(snapshot)));
        }
    }
    args.action()
}

pub(super) fn tail_reply(id: &str, entries: Vec<Value>, kind: &str) -> ToolResult {
    let data = obj(vec![("untrusted_content", Value::Bool(true)), ("entries", Value::Arr(entries))]).to_json();
    ToolResult::ok(
        id,
        format!("<<<UNTRUSTED_WEB_PAGE_DATA source={kind}>>>\n{data}\n<<<END_UNTRUSTED_WEB_PAGE_DATA>>>"),
        kind,
    )
    .with_data(data)
}

pub(super) fn batch_reply(id: &str, batch: &AiBatchResult, single: bool) -> ToolResult {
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
                ("summary", s(&a.summary)),
            ]),
            Err(e) => obj(vec![
                ("index", integer(item.index as u64)),
                ("outcome", s(tool_error(id, e).outcome.slug())),
                ("error", s(e.to_string())),
            ]),
        })
        .collect::<Vec<_>>();
    let data = if single {
        items[0].clone()
    } else {
        obj(vec![
            ("results", Value::Arr(items)),
            ("completed", integer(batch.completed as u64)),
            ("navigated", Value::Bool(batch.navigated)),
            ("stopped_early", Value::Bool(batch.stopped_early)),
        ])
    };
    let mut json = data.to_json();
    if let Some(diff) = &batch.diff {
        // Both components are JSON objects produced by their respective writers.
        json.pop();
        json.push_str(",\"diff\":");
        json.push_str(&format_diff_json(diff));
        json.push('}');
    }
    let errors = || batch.results.iter().filter_map(|r| r.outcome.as_ref().err());
    let error = errors()
        .find(|e| matches!(e, AiActionError::CaptchaDetected { .. } | AiActionError::PermissionRequiresHuman { .. }))
        .or_else(|| errors().next());
    if let Some(e) = error {
        tool_error(id, e).with_data(json)
    } else {
        ToolResult::ok(id, &json, "actions completed").with_data(json)
    }
}

pub(super) fn cli_call(cmd: &str, args: &[(String, String)]) -> Result<ServiceCall, String> {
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
        call_id: "cmd".into(),
        tool: tool.into(),
        args: Value::Obj(fields).to_json(),
        caller: None,
        origin: makepad_ai_services::CallOrigin::Remote,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn browser_manifest_validates() {
        manifest().validate().unwrap();
    }
    #[test]
    fn navigate_refuses_non_http_urls() {
        for url in ["file:///etc/passwd", "javascript:alert(1)", "data:text/plain,no"] {
            assert!(!allowed_url(url));
        }
    }
}
