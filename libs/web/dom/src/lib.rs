#![forbid(unsafe_code)]

//! The DOM of the MakepadOS web browser: an arena tree, the WHATWG HTML
//! tokenizer and tree builder that fill it, HTML serialization, and event
//! and mutation-observer bookkeeping. It depends on `std` alone; script
//! callbacks are opaque ids the script runtime resolves.

pub mod entities;
pub mod events;
pub mod node;
mod serialize;
mod shadow;
pub mod tokenizer;
pub mod tree;
pub mod tree_builder;

pub use events::{
    composed_path_for, compute_composed_event_path, compute_event_path, dispatch_event, Event, EventDispatch,
    EventPathStep, EventPhase, Invocation, ListenerId, ListenerOptions, MutationKind, MutationObserverInit,
    MutationRecord, ObserverId,
};
pub use node::{
    Attr, AttrNamespace, DoctypeData, DomError, ElementData, FormControlState, Namespace, Node, NodeData,
    NodeId, PseudoState, QuirksMode, ShadowMode,
};
pub use shadow::{
    is_valid_shadow_host_tag, DOCUMENT_POSITION_CONTAINED_BY, DOCUMENT_POSITION_CONTAINS,
    DOCUMENT_POSITION_DISCONNECTED, DOCUMENT_POSITION_FOLLOWING, DOCUMENT_POSITION_IMPLEMENTATION_SPECIFIC,
    DOCUMENT_POSITION_PRECEDING,
};
pub use tree::Dom;
pub use tree_builder::{HtmlParser, ParseStep, MAX_TREE_DEPTH};
