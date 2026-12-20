#![forbid(unsafe_code)]

//! Browser automation for control workers. Storage, placement, document identity
//! and action authority always belong to the supplied browser host.

pub mod actions;
pub mod context;
pub mod engine;
pub mod fork;
pub mod mcp;
pub mod multimodal;
pub mod screenshot;
pub mod snapshot;
pub mod taint;
pub mod wait;
pub mod webmcp;

pub use actions::*;
pub use context::*;
pub use engine::*;
pub use screenshot::*;
pub use snapshot::*;
pub use taint::{EgressPolicy, Tainted};
pub use wait::*;
pub use makepad_web_runtime::{
    BrowserContext, BrowserContextId as ContextId, BrowserHost, DocIncarnation, ForkOptions, FrameId,
    HostError, InProcessBrowserHost, IsolatedBrowserHost, IsolatedWorldSpec, TabHandle as TabId,
};
pub use makepad_web_types as wt;
