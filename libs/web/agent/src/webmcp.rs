#![forbid(unsafe_code)]

//! Browser policy for untrusted tools. The registry holds only host policy.
//! Descriptors are derived from live placements and never survive a navigation.
use crate::*;
use makepad_ai_services::wire::Risk;
use makepad_strict_json::{parse_depth, Value, TOOL_JSON_DEPTH};
use makepad_web_runtime::{sanitize_untrusted, valid_webmcp_schema};
use std::collections::{BTreeSet, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use wt::webmcp::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebMcpTool {
    pub descriptor: WebMcpToolDescriptor,
    pub effective_risk: Risk,
}

#[derive(Default)]
pub struct WebMcpRegistry {
    /// Exact (origin, name) pairs independently vetted by the embedding host.
    pub verified_read_only: BTreeSet<(String, String)>,
    pub sensitive_origins: BTreeSet<String>,
    pub tainted_chain: bool,
    serial: AtomicU64,
}

// Parse before cleaning: JSON escapes must not hide tags. A key that would
// change under sanitization is ambiguous and cannot safely be addressed.
fn clean_json(value: &mut Value) -> bool {
    match value {
        Value::Str(text) => *text = sanitize_untrusted(text, text.len()),
        Value::Obj(fields) => return fields.iter_mut().all(|(key, value)|
            *key == sanitize_untrusted(key, key.len()) && clean_json(value)),
        Value::Arr(items) => return items.iter_mut().all(clean_json),
        _ => {}
    }
    true
}

fn write_only(schema: &Value) -> bool {
    match schema {
        Value::Obj(fields) => fields.iter().any(|(key, value)|
            key == "writeOnly" && value.as_bool() == Some(true) || write_only(value)),
        Value::Arr(items) => items.iter().any(write_only),
        _ => false,
    }
}

impl WebMcpRegistry {
    /// Stamp each descriptor from the authenticated placement, ignoring all
    /// provenance supplied by the site. Reject ambiguous duplicate names.
    pub fn from_document(&self, origin: &str, frame: FrameId, doc: DocIncarnation,
        descriptors: Vec<WebMcpToolDescriptor>) -> Vec<WebMcpTool>
    {
        let trusted = makepad_web_net::Url::parse(origin).is_ok_and(|url| matches!(url.scheme(), "http" | "https")
            && makepad_web_net::is_potentially_trustworthy(&url) && url.origin().to_string() == origin);
        if doc.0 == 0 || !trusted || descriptors.len() > MAX_WEBMCP_TOOLS_PER_DOC {
            return Vec::new();
        }
        let mut names = HashSet::new();
        if descriptors.iter().any(|d| !names.insert(&d.name)) { return Vec::new(); }
        descriptors.into_iter().filter_map(|mut d| {
            if !valid_webmcp_name(&d.name) || !valid_webmcp_schema(&d.input_schema_json) { return None; }
            let mut schema = parse_depth(d.input_schema_json.as_bytes(), 16).ok()?;
            if !clean_json(&mut schema) { return None; }
            d.input_schema_json = schema.to_json();
            if d.input_schema_json.len() > MAX_WEBMCP_SCHEMA_BYTES { return None; }
            d.description = sanitize_untrusted(&d.description, MAX_WEBMCP_DESC_BYTES);
            d.origin = origin.to_owned();
            d.frame_id = frame.0;
            d.doc_incarnation = doc.0;
            let effective_risk = if d.annotations.read_only_hint && !d.annotations.destructive_hint
                && !d.annotations.open_world_hint && !self.tainted_chain && !self.sensitive_origins.contains(origin)
                && self.verified_read_only.contains(&(d.origin.clone(), d.name.clone()))
                && !matches!(d.source, WebMcpSource::DeclarativeForm { auto_submit: true, .. })
                && !write_only(&schema)
            { Risk::Act } else { Risk::Destructive };
            Some(WebMcpTool { descriptor: d, effective_risk })
        }).collect()
    }

    pub fn next_call_id(&self) -> Result<u64, Error> {
        self.serial.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map(|n| n + 1).map_err(|_| Error::Unavailable("WebMCP call IDs exhausted"))
    }
}

pub fn checked_arguments(args: &Value) -> Result<String, Error> {
    if !matches!(args, Value::Obj(_)) { return Err(Error::Invalid("expected object arguments")); }
    let json = args.to_json();
    if json.len() > MAX_WEBMCP_RESULT_BYTES || makepad_strict_json::nesting_depth(json.as_bytes()) > TOOL_JSON_DEPTH {
        return Err(Error::Invalid("WebMCP arguments exceed the wire budget"));
    }
    Ok(json)
}

pub fn clean_outcome(outcome: WebMcpOutcome) -> WebMcpOutcome {
    use WebMcpOutcome::*;
    match outcome {
        Ok { result_json, truncated } => {
            if result_json.len() <= MAX_WEBMCP_RESULT_BYTES {
                if let Result::Ok(mut value) = parse_depth(result_json.as_bytes(), TOOL_JSON_DEPTH) {
                    if clean_json(&mut value) {
                        let result_json = value.to_json();
                        if result_json.len() <= MAX_WEBMCP_RESULT_BYTES { return Ok { result_json, truncated }; }
                    }
                }
            }
            Error { code: WebMcpErrorCode::ExecutionFailed, message: "Invalid tool output".into() }
        }
        Error { code, message } => Error { code, message: sanitize_untrusted(&message, MAX_WEBMCP_DESC_BYTES) },
        UserInteractionRequired { reason } =>
            UserInteractionRequired { reason: sanitize_untrusted(&reason, MAX_WEBMCP_DESC_BYTES) },
    }
}

impl<H: BrowserHost> AgentEngine<H> {
    /// With no frame filter, list the root and every live child of this tab.
    pub fn webmcp_list(&self, target: &TargetAddress, frame: Option<FrameId>) -> Result<Vec<WebMcpTool>, Error> {
        let tree = match self.validate(target) {
            Err(Error::Host(HostError::PrivateTabRefused)) => return Ok(Vec::new()),
            other => other?,
        };
        let mut tools = Vec::new();
        let mut queried = Vec::new();
        for node in tree.frames {
            if frame.is_some_and(|id| id != node.frame_id) || node.doc_incarnation.0 == 0
                || (node.is_oopif && node.placement.is_none())
                || target.session_id.0.policy.check(&node.url).is_err() { continue; }
            let descriptors = self.host.webmcp_list(target.context_id, target.tab_id, node.frame_id)?;
            tools.extend(self.webmcp.from_document(&node.origin.to_string(), node.frame_id, node.doc_incarnation, descriptors));
            queried.push(TargetAddress { frame_id: node.frame_id, doc_incarnation: node.doc_incarnation, ..target.clone() });
        }
        self.validate_frames(target, queried.iter())?;
        Ok(tools)
    }

    /// The caller supplies arguments, never the trusted confirmation bit.
    pub fn webmcp_call(&self, t: &TargetAddress, expected_origin: &str, name: &str, arguments: &Value,
        confirm: impl FnOnce(Approval<'_>) -> bool) -> Result<ActionEffectBundle, Error>
    {
        let _guard = self.begin(t)?;
        let lookup = || self.webmcp_list(t, Some(t.frame_id))?.into_iter()
            .find(|tool| tool.descriptor.name == name && tool.descriptor.origin == expected_origin)
            .ok_or(Error::Stale);
        let tool = lookup()?;
        let arguments_json = checked_arguments(arguments)?;
        if !confirm(Approval { target: t, risk: tool.effective_risk, webmcp: Some(&tool.descriptor),
            grant: None, destination: Some(expected_origin), history: None }) {
            return Err(Error::Denied);
        }
        let before = self.before(t)?;
        if lookup()? != tool { return Err(Error::Stale); }
        let invocation = WebMcpInvocation {
            call_id: self.webmcp.next_call_id()?, name: name.into(), arguments_json,
            expected_doc_incarnation: t.doc_incarnation.0, expected_origin: expected_origin.into(), user_confirmed: true,
        };
        let outcome = self.host.webmcp_invoke(t.context_id, t.tab_id, t.frame_id, invocation)?;
        self.finish(t, before, ActionOutcome::WebMcp(clean_outcome(outcome)))
    }
}
