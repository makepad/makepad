//! What every app tells the assistant about itself, and the risk rules its
//! manifest keeps.
//!
//! An app pushes an [`AppContextSnapshot`] line whenever its view, document,
//! selection or focus changes, answers a `state` tool that only reads, and
//! declares every irreversible tool [`Risk::Destructive`].

use crate::wire::{truncate_to_char_boundary, Risk, ServiceManifest, MAX_CONTEXT_BYTES};
use makepad_micro_serde::*;

/// Selected items one snapshot names; the rest are counted.
pub const MAX_SELECTION_ITEMS: usize = 8;
/// Bytes of one field of a snapshot, so a long path cannot push the others out.
const MAX_FIELD_BYTES: usize = 240;

/// The baseline state of one app instance.
#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct AppContextSnapshot {
    /// The active view: `list`, `editor`, `reader`, `settings.displays`.
    pub view: String,
    /// The file, note, URL or tab in front.
    pub active_item: Option<String>,
    pub selection: Vec<String>,
    /// A text input or document takes typing now.
    pub editable: bool,
    /// One or two sentences on where things stand.
    pub summary: String,
}

/// One line of `text`: control characters become spaces and the end is cut.
fn field(text: &str) -> String {
    let mut out: String = text.trim().chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    truncate_to_char_boundary(&mut out, MAX_FIELD_BYTES);
    out
}

impl AppContextSnapshot {
    /// The snapshot as the volatile context line, at most
    /// [`MAX_CONTEXT_BYTES`] and never cut inside a character.
    pub fn to_compact_line(&self) -> String {
        let mut parts = vec![format!("view={}", field(&self.view))];
        if let Some(item) = &self.active_item {
            parts.push(format!("item={}", field(item)));
        }
        if !self.selection.is_empty() {
            let mut list = self.selection.iter().take(MAX_SELECTION_ITEMS).map(|s| field(s)).collect::<Vec<_>>().join(", ");
            let more = self.selection.len().saturating_sub(MAX_SELECTION_ITEMS);
            if more != 0 {
                list.push_str(&format!(" (+{more} more)"));
            }
            parts.push(format!("selected={list}"));
        }
        if self.editable {
            parts.push("editable".into());
        }
        if !self.summary.trim().is_empty() {
            parts.push(field(&self.summary));
        }
        let mut line = parts.join(" | ");
        truncate_to_char_boundary(&mut line, MAX_CONTEXT_BYTES);
        line
    }
}

/// The risk rules of a manifest: it is valid, its `state` tool only reads,
/// and each of `irreversible` is declared [`Risk::Destructive`].
pub fn validate_app_contract(manifest: &ServiceManifest, irreversible: &[&str]) -> Result<(), String> {
    manifest.validate()?;
    match manifest.tool("state") {
        Some(tool) if tool.risk == Risk::Read => {}
        Some(_) => return Err(format!("{}.state must be Risk::Read", manifest.id)),
        None => return Err(format!("{} has no `state` tool", manifest.id)),
    }
    for name in irreversible {
        match manifest.tool(name) {
            Some(tool) if tool.risk == Risk::Destructive => {}
            Some(_) => return Err(format!("{}.{name} cannot be undone: it must be Risk::Destructive", manifest.id)),
            None => return Err(format!("{} has no `{name}` tool", manifest.id)),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::ToolDef;

    #[test]
    fn a_snapshot_is_one_bounded_line_cut_between_characters() {
        let mut snapshot = AppContextSnapshot {
            view: "editor".into(),
            active_item: Some("note\none".into()),
            selection: (0..11).map(|i| format!("row{i}")).collect(),
            editable: true,
            summary: "Draft.".into(),
        };
        assert_eq!(
            snapshot.to_compact_line(),
            "view=editor | item=note one | selected=row0, row1, row2, row3, row4, row5, row6, row7 (+3 more) | editable | Draft."
        );
        // Three-byte characters in every field: each cut and the total cap
        // land between characters.
        snapshot.selection = vec!["界".repeat(400); 9];
        snapshot.summary = "界".repeat(400);
        let line = snapshot.to_compact_line();
        assert!(line.len() <= MAX_CONTEXT_BYTES && line.len() > MAX_CONTEXT_BYTES - 4, "{}", line.len());
        assert!(line.ends_with('界'));
    }

    #[test]
    fn a_contract_wants_a_read_state_tool_and_destructive_irreversible_tools() {
        let tool = |name: &str, risk| ToolDef::new(name, "Does it.", r#"{"type":"object","properties":{}}"#, risk);
        let good = ServiceManifest::new("notes", "Notes", "Notes.")
            .with_tool(tool("state", Risk::Read))
            .with_tool(tool("delete", Risk::Destructive));
        assert_eq!(validate_app_contract(&good, &["delete"]), Ok(()));
        let soft = ServiceManifest::new("notes", "Notes", "Notes.")
            .with_tool(tool("state", Risk::Read))
            .with_tool(tool("delete", Risk::Act));
        assert!(validate_app_contract(&soft, &["delete"]).is_err());
        let silent = ServiceManifest::new("notes", "Notes", "Notes.");
        assert!(validate_app_contract(&silent, &[]).is_err());
    }
}
