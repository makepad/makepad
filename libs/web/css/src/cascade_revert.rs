//! Cascade rollback boundaries shared by ordinary and custom properties.
use crate::shorthand::trim;
use crate::tokenizer::Token;
use crate::values::comp_ident;

pub(crate) fn revert_kind(v: &[Token]) -> Option<RevertKind> {
    match comp_ident(trim(v))? {
        w if w.eq_ignore_ascii_case("revert") => Some(RevertKind::Origin),
        w if w.eq_ignore_ascii_case("revert-layer") => Some(RevertKind::Layer),
        w if w.eq_ignore_ascii_case("revert-rule") => Some(RevertKind::Rule),
        _ => None,
    }
}

/// Which rollback boundary a CSS-wide revert keyword targets.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RevertKind {
    Origin,
    Layer,
    Rule,
}

/// Where a declaration sits in the cascade: its origin (0 UA normal, 1
/// author, 2 UA important), context (0 UA, 1 hints, 2 `:host`, 3 `::slotted`,
/// 4 author tree, 5 inline), cascade layer rank, importance and rule identity.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stage {
    pub(crate) origin: u8,
    pub(crate) context: u8,
    pub(crate) layer_rank: u32,
    pub(crate) important: bool,
    pub(crate) rule_id: u32,
}

impl Stage {
    /// True when an earlier declaration at `earlier` is rolled back by a revert
    /// of `kind` at `self`.
    pub(crate) fn reverts(self, earlier: Stage, kind: RevertKind) -> bool {
        match kind {
            RevertKind::Origin => earlier.origin == self.origin,
            RevertKind::Layer => {
                // Inline normal lies between an author layer's normal and
                // important levels. Inline important has its own rollback boundary.
                let intervening_inline = self.important && self.context == 4 && earlier.context == 5 && !earlier.important;
                earlier.origin == self.origin && (intervening_inline || (earlier.context == self.context
                    && (self.context == 5 || earlier.layer_rank >= self.layer_rank)))
            }
            RevertKind::Rule => {
                earlier.origin == self.origin
                    && earlier.context == self.context
                    && earlier.rule_id == self.rule_id
                    && earlier.important == self.important
            }
        }
    }
}
