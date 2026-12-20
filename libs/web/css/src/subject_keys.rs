#![forbid(unsafe_code)]
//! The static subject keys a rule set buckets each selector under.

use crate::selector::{PseudoClass, SimpleSelector};

/// A static subject key extracted from a compound selector for bucketed lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubjectKey {
    Id(String),
    Class(String),
    /// `(lowercase_attr_name, optional_lowercase_tag)`
    Attr(String, Option<String>),
    Tag(String),
    Root,
}

fn plain_subject_key(simples: &[SimpleSelector]) -> Option<SubjectKey> {
    let mut id: Option<&String> = None;
    let mut class: Option<&String> = None;
    let mut attr: Option<&String> = None;
    let mut tag: Option<&String> = None;
    let mut is_root = false;
    for s in simples {
        match s {
            SimpleSelector::Id(v) if id.is_none() => id = Some(v),
            SimpleSelector::Class(v) if class.is_none() => class = Some(v),
            SimpleSelector::Attr { name, .. } if attr.is_none() => attr = Some(name),
            SimpleSelector::Type(_, v) if tag.is_none() => tag = Some(v),
            SimpleSelector::Pseudo(PseudoClass::Root) => is_root = true,
            _ => {}
        }
    }
    if let Some(id) = id {
        Some(SubjectKey::Id(id.clone()))
    } else if let Some(class) = class {
        Some(SubjectKey::Class(class.clone()))
    } else if let Some(attr) = attr {
        Some(SubjectKey::Attr(attr.to_ascii_lowercase(), tag.map(|t| t.to_ascii_lowercase())))
    } else if let Some(tag) = tag {
        Some(SubjectKey::Tag(tag.to_ascii_lowercase()))
    } else if is_root {
        Some(SubjectKey::Root)
    } else {
        None
    }
}

/// Extracts static bucket keys for `subject`, unwrapping non-negated `:is()`/`:where()`
/// functional selectors when every matchable branch yields a key. Returns `false` if the
/// selector must be placed in the universal bucket.
pub fn extract_subject_keys(subject: &[SimpleSelector], out: &mut Vec<SubjectKey>) -> bool {
    if let Some(k) = plain_subject_key(subject) {
        out.push(k);
        return true;
    }
    for s in subject {
        let SimpleSelector::Pseudo(PseudoClass::Is(list) | PseudoClass::Where(list)) = s else { continue };
        let mut keys = Vec::new();
        let mut any_branch = false;
        let mut all_keyed = true;
        for branch in &list.selectors {
            // A pseudo-element inside `:is()`/`:where()` never matches (selector_match.rs:90).
            if branch.pseudo_element.is_some() {
                continue;
            }
            any_branch = true;
            if !branch.compounds.first().is_some_and(|c| extract_subject_keys(&c.simples, &mut keys)) {
                all_keyed = false;
                break;
            }
        }
        if any_branch && all_keyed {
            out.extend(keys);
            return true;
        }
    }
    false
}
