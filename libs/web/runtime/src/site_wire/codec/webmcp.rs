#![forbid(unsafe_code)]
//! Validate borrowed fields before allocating strings or crossing the site boundary.
use super::*;
use makepad_strict_json as json;
use wt::webmcp::*;

pub(super) fn command_version(cmd: &SiteCommand) -> u8 {
    match cmd {
        SiteCommand::Query { query: SiteQuery::WebMcpList | SiteQuery::WebMcpInvoke(_)
            | SiteQuery::WebMcpCancel { .. }, .. } => WEBMCP_WIRE_VERSION,
        _ => SITE_WIRE_VERSION,
    }
}

pub(super) fn reply_version(reply: &SiteReply) -> u8 {
    match reply {
        SiteReply::WebMcpTools(_) | SiteReply::WebMcpResult(_) => WEBMCP_WIRE_VERSION,
        _ => SITE_WIRE_VERSION,
    }
}

pub(super) fn event_version(event: &SiteEvent) -> u8 {
    match event {
        SiteEvent::Runtime { event: RuntimeEvent::WebMcpToolsChanged { .. }, .. } => WEBMCP_WIRE_VERSION,
        SiteEvent::QueryReply { reply, .. } => reply_version(reply),
        _ => SITE_WIRE_VERSION,
    }
}

fn bounded<'a>(input: &mut Decoder<'a>, limit: usize) -> Result<&'a str> {
    let size = input.length(1)?;
    if size > limit { return Err(invalid("WebMCP field length")); }
    std::str::from_utf8(take(input, size)?).map_err(|_| invalid("WebMCP UTF-8"))
}

fn name(input: &mut Decoder<'_>) -> Result<String> {
    let value = bounded(input, MAX_WEBMCP_NAME_BYTES)?;
    if !valid_webmcp_name(value) { return Err(invalid("WebMCP name")); }
    Ok(value.into())
}

fn valid_payload(value: &str, object: bool) -> bool {
    value.len() <= MAX_WEBMCP_RESULT_BYTES && json::nesting_depth(value.as_bytes()) <= json::TOOL_JSON_DEPTH
        && json::parse_depth(value.as_bytes(), json::TOOL_JSON_DEPTH)
            .is_ok_and(|v| !object || matches!(v, json::Value::Obj(_)))
}

pub(crate) fn valid_webmcp_arguments(value: &str) -> bool { valid_payload(value, true) }

fn payload(input: &mut Decoder<'_>, object: bool) -> Result<String> {
    let value = bounded(input, MAX_WEBMCP_RESULT_BYTES)?;
    if !valid_payload(value, object) { return Err(invalid("WebMCP JSON")); }
    Ok(value.into())
}

fields!(WebMcpAnnotations, read_only_hint, destructive_hint, idempotent_hint, open_world_hint);
variants!(WebMcpSource {
    0 => Imperative, 1 => DeclarativeForm { node_id, auto_submit },
});
variants!(WebMcpErrorCode {
    0 => NotFound, 1 => StaleDocument, 2 => OriginMismatch, 3 => ValidationFailed,
    4 => PermissionDenied, 5 => Aborted, 6 => ExecutionFailed, 7 => PrivateTabBlocked,
});

impl Wire for WebMcpToolDescriptor {
    const MAX_ITEMS: usize = MAX_WEBMCP_TOOLS_PER_DOC;

    fn put(&self, out: &mut Vec<u8>) -> Result<()> {
        self.name.put(out)?;
        self.description.put(out)?;
        self.input_schema_json.put(out)?;
        self.annotations.put(out)?;
        self.source.put(out)?;
        self.origin.put(out)?;
        self.frame_id.put(out)?;
        self.doc_incarnation.put(out)
    }

    fn get(input: &mut Decoder<'_>) -> Result<Self> {
        let name = name(input)?;
        let description = bounded(input, MAX_WEBMCP_DESC_BYTES)?.into();
        let schema = bounded(input, MAX_WEBMCP_SCHEMA_BYTES)?;
        if !crate::valid_webmcp_schema(schema) { return Err(invalid("WebMCP schema")); }
        Ok(Self {
            name, description, input_schema_json: schema.into(),
            annotations: Wire::get(input)?, source: Wire::get(input)?,
            origin: bounded(input, crate::a11y::MAX_URL_BYTES)?.into(),
            frame_id: Wire::get(input)?, doc_incarnation: Wire::get(input)?,
        })
    }
}

impl Wire for WebMcpInvocation {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> {
        self.call_id.put(out)?;
        self.name.put(out)?;
        self.arguments_json.put(out)?;
        self.expected_doc_incarnation.put(out)?;
        self.expected_origin.put(out)?;
        self.user_confirmed.put(out)
    }

    fn get(input: &mut Decoder<'_>) -> Result<Self> {
        let call = Self {
            call_id: Wire::get(input)?, name: name(input)?, arguments_json: payload(input, true)?,
            expected_doc_incarnation: Wire::get(input)?,
            expected_origin: bounded(input, crate::a11y::MAX_URL_BYTES)?.into(),
            user_confirmed: Wire::get(input)?,
        };
        if call.expected_doc_incarnation == 0 { return Err(invalid("WebMCP document")); }
        Ok(call)
    }
}

impl Wire for WebMcpOutcome {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> {
        match self {
            Self::Ok { result_json, truncated } => {
                out.push(0);
                result_json.put(out)?;
                truncated.put(out)
            }
            Self::UserInteractionRequired { reason } => {
                out.push(1);
                reason.put(out)
            }
            Self::Error { code, message } => {
                out.push(2);
                code.put(out)?;
                message.put(out)
            }
        }
    }

    fn get(input: &mut Decoder<'_>) -> Result<Self> {
        Ok(match u8::get(input)? {
            0 => Self::Ok { result_json: payload(input, false)?, truncated: Wire::get(input)? },
            1 => Self::UserInteractionRequired { reason: bounded(input, MAX_WEBMCP_DESC_BYTES)?.into() },
            2 => Self::Error { code: Wire::get(input)?, message: bounded(input, MAX_WEBMCP_DESC_BYTES)?.into() },
            _ => return Err(invalid("WebMCP outcome tag")),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn w4a_wire_versions_and_hostile_fields() {
        let tool = WebMcpToolDescriptor {
            name: "lookup".into(), description: "Search".into(), input_schema_json: r#"{"type":"object"}"#.into(),
            annotations: WebMcpAnnotations { read_only_hint: true, ..Default::default() },
            source: WebMcpSource::DeclarativeForm { node_id: 7, auto_submit: false },
            origin: "https://shop.test".into(), frame_id: 9, doc_incarnation: 11,
        };
        let list = |tools| encode_reply(&SiteReply::WebMcpTools(tools)).unwrap();
        let mut bytes = list(vec![tool.clone()]);
        assert_eq!(bytes[1], WEBMCP_WIRE_VERSION);
        assert!(matches!(decode_reply(&bytes), Ok(SiteReply::WebMcpTools(v)) if v == [tool.clone()]));
        for n in 0..bytes.len() { assert!(decode_reply(&bytes[..n]).is_err()); }
        // A v3 downgrade fails the typed record check. An outer envelope
        // masquerading as a record fails earlier at the header boundary.
        bytes[1] = SITE_WIRE_VERSION;
        assert!(matches!(decode_reply(&bytes), Err(SiteError::ProtocolMismatch {
            expected: WEBMCP_WIRE_VERSION, found: SITE_WIRE_VERSION,
        })));
        bytes[1] = crate::site_wire::SITE_WIRE_VERSION;
        assert!(matches!(decode_reply(&bytes), Err(SiteError::ProtocolMismatch {
            expected: SITE_WIRE_VERSION, found: crate::site_wire::SITE_WIRE_VERSION,
        })));
        let mut plain = encode_reply(&SiteReply::Done).unwrap();
        plain[1] = WEBMCP_WIRE_VERSION;
        assert!(matches!(decode_reply(&plain), Err(SiteError::ProtocolMismatch { expected: SITE_WIRE_VERSION, .. })));
        assert!(decode_reply(&list(vec![tool.clone(); MAX_WEBMCP_TOOLS_PER_DOC + 1])).is_err());
        let deep = format!(r#"{{"type":"object","default":{}0{}}}"#, "[".repeat(16), "]".repeat(16));
        for invalid in [
            WebMcpToolDescriptor { name: "bad name".into(), ..tool.clone() },
            WebMcpToolDescriptor { input_schema_json: deep, ..tool.clone() },
            WebMcpToolDescriptor { input_schema_json: format!(r#"{{"type":"object","title":"{}"}}"#, "x".repeat(MAX_WEBMCP_SCHEMA_BYTES)), ..tool.clone() },
            WebMcpToolDescriptor { description: "x".repeat(MAX_WEBMCP_DESC_BYTES + 1), ..tool.clone() },
        ] {
            assert!(decode_reply(&list(vec![invalid])).is_err());
        }
        let call = WebMcpInvocation {
            call_id: 22, name: tool.name, arguments_json: "{}".into(), user_confirmed: true,
            expected_origin: tool.origin, expected_doc_incarnation: tool.doc_incarnation,
        };
        let request = |call| encode_command(&SiteCommand::Query {
            tab_id: 9, req_id: 4, query: SiteQuery::WebMcpInvoke(call),
        }).unwrap();
        assert!(matches!(decode_command(&request(call.clone())),
            Ok(SiteCommand::Query { query: SiteQuery::WebMcpInvoke(v), .. }) if v == call));
        assert!(decode_command(&request(WebMcpInvocation { expected_doc_incarnation: 0, ..call.clone() })).is_err());
        for text in ["[]", r#"{"key":0,"key":1}"#, &format!(r#"{{"key":"{}"}}"#, "x".repeat(MAX_WEBMCP_RESULT_BYTES))] {
            assert!(decode_command(&request(WebMcpInvocation { arguments_json: text.into(), ..call.clone() })).is_err());
        }
        let result = |result_json| encode_event(&SiteEvent::QueryReply {
            req_id: 4, reply: SiteReply::WebMcpResult(WebMcpOutcome::Ok { result_json, truncated: false }),
        }).unwrap();
        assert!(decode_event(&result("null".into())).is_ok());
        assert!(decode_event(&result(format!("{}0{}", "[".repeat(65), "]".repeat(65)))).is_err());
        assert!(decode_event(&result(format!(r#""{}""#, "x".repeat(MAX_WEBMCP_RESULT_BYTES)))).is_err());
        for (doc_incarnation, tool_count) in [(11, 65), (0, 1)] {
            let notice = SiteEvent::Runtime { tab_id: 9, event: RuntimeEvent::WebMcpToolsChanged { doc_incarnation, tool_count } };
            assert!(decode_event(&encode_event(&notice).unwrap()).is_err());
        }
    }
}
