#![forbid(unsafe_code)]
//! WebMCP tool discovery and invocation across a document boundary.

/// Maximum number of tools registered in one document.
pub const MAX_WEBMCP_TOOLS_PER_DOC: usize = 64;
/// Maximum UTF-8 byte length of a tool name.
pub const MAX_WEBMCP_NAME_BYTES: usize = 128;
/// Maximum UTF-8 byte length of a sanitized description.
pub const MAX_WEBMCP_DESC_BYTES: usize = 512;
/// Maximum UTF-8 byte length of a JSON input schema.
pub const MAX_WEBMCP_SCHEMA_BYTES: usize = 16 * 1024;
/// Maximum UTF-8 byte length of a JSON result.
pub const MAX_WEBMCP_RESULT_BYTES: usize = 64 * 1024;

/// Untrusted site hints. Only host policy determines the confirmation floor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WebMcpAnnotations {
    pub read_only_hint: bool,
    pub destructive_hint: bool,
    pub idempotent_hint: bool,
    pub open_world_hint: bool,
}

/// How a document exposes a tool. Form node IDs belong to that document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebMcpSource {
    Imperative,
    DeclarativeForm { node_id: u32, auto_submit: bool },
}

/// A bounded tool definition with host-verified provenance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebMcpToolDescriptor {
    pub name: String,
    pub description: String,       // Sanitize in the runtime and again at the host.
    pub input_schema_json: String, // Validated JSON Schema object
    pub annotations: WebMcpAnnotations,
    pub source: WebMcpSource,
    /// Host-stamped origin of the document offering this tool.
    pub origin: String,
    pub frame_id: u64,
    pub doc_incarnation: u64,
}

/// Minimum host confirmation level for a tool invocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebMcpRiskFloor {
    /// Allowed only when host policy explicitly allowlists origin + verified read-only tool.
    Act,
    /// Default for all non-read-only, auto-submit, sensitive-origin, or tainted-chain calls.
    Destructive,
}

/// A call bound to the origin and document that offered the tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebMcpInvocation {
    pub call_id: u64,
    pub name: String,
    pub arguments_json: String,
    pub expected_doc_incarnation: u64,
    pub expected_origin: String,
    pub user_confirmed: bool,
}

/// A result, a request for host-mediated interaction, or a terminal failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebMcpOutcome {
    Ok { result_json: String, truncated: bool },
    UserInteractionRequired { reason: String },
    Error { code: WebMcpErrorCode, message: String },
}

/// Stable failure categories shared by the runtime and agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebMcpErrorCode {
    NotFound, StaleDocument, OriginMismatch, ValidationFailed,
    PermissionDenied, Aborted, ExecutionFailed, PrivateTabBlocked,
}

/// Only ASCII names can cross the site boundary or form part of a projected tool name.
pub fn valid_webmcp_name(name: &str) -> bool {
    (1..=MAX_WEBMCP_NAME_BYTES).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webmcp_name_bounds() {
        assert!(valid_webmcp_name("browser__navigate.0-1"));
        assert!(valid_webmcp_name(&"a".repeat(128)));
        for bad in ["", "a\0", "a/b", "a b", "a\u{e0041}", &"a".repeat(129)] {
            assert!(!valid_webmcp_name(bad));
        }
    }
}
