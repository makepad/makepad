#![forbid(unsafe_code)]

//! The DOM of the MakepadOS web browser: an arena tree, the WHATWG HTML
//! tokenizer and tree builder that fill it, HTML serialization, and event
//! and mutation-observer bookkeeping. It depends on `std` alone; script
//! callbacks are opaque ids the script runtime resolves.

pub mod atom;
mod dirty;
pub mod entities;
pub mod events;
pub mod name_validation;
pub mod node;
mod serialize;
mod shadow;
mod snapshot;
mod soa;
pub mod tokenizer;
pub mod tree;
mod tree_attrs;
pub mod tree_builder;
mod tree_replace;
#[cfg(test)]
mod dod5a_tests;

pub use atom::{AtomId, DomAtomTable};

pub use dirty::{DomDirtyDelta, DomDirtyFlags, MAX_DIRTY_ATTR_NODES, MAX_DIRTY_TREE_PARENTS};
pub use events::{
    composed_path_for, compute_composed_event_path, compute_composed_event_path_with_related,
    compute_event_path, dispatch_event, Event, EventDispatch, EventPathStep, EventPhase, Invocation,
    ListenerId, ListenerOptions, MutationKind, MutationObserverInit, MutationRecord, ObserverId,
};
pub use name_validation::{
    is_valid_attribute_local_name, is_valid_attribute_local_name_utf16, is_valid_doctype_name,
    is_valid_doctype_name_utf16, is_valid_element_local_name, is_valid_element_local_name_utf16,
    is_valid_namespace_prefix, is_valid_namespace_prefix_utf16, is_valid_processing_instruction,
    is_valid_processing_instruction_utf16, is_valid_xml_name, is_valid_xml_name_utf16,
    validate_and_extract_attr_ns, validate_and_extract_element_ns, NameValidationError,
    XMLNS_NAMESPACE, XML_NAMESPACE,
};
pub use node::{
    Attr, AttrNamespace, DoctypeData, DomError, ElementData, FormControlState, Namespace, Node, NodeData,
    NodeId, PseudoState, QuirksMode, ShadowMode, ShadowRootOptions, SlotAssignmentMode,
};
pub use serialize::HtmlSerializeOptions;
pub use snapshot::ElementSnapshot;
pub use soa::node_dirty;
pub use soa::node_dirty::{DIRTY_ATTR, DIRTY_DESCENDANTS, DIRTY_PSEUDO, DIRTY_SELF, DIRTY_TEXT};
pub use shadow::{
    is_valid_shadow_host_tag, DOCUMENT_POSITION_CONTAINED_BY, DOCUMENT_POSITION_CONTAINS,
    DOCUMENT_POSITION_DISCONNECTED, DOCUMENT_POSITION_FOLLOWING, DOCUMENT_POSITION_IMPLEMENTATION_SPECIFIC,
    DOCUMENT_POSITION_PRECEDING,
};
pub use tree::Dom;
pub use tree_builder::{HtmlParser, ParseStep, MAX_TREE_DEPTH};
