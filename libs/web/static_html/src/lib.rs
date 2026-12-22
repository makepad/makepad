#![forbid(unsafe_code)]
//! Static HTML and CSS for any Makepad UI, on the web renderer's GPU stack, with nothing that
//! can run, load or navigate.
//!
//! The crate graph is the guarantee: this crate depends on the DOM, CSS, layout, paint and
//! renderer crates and on nothing that executes script or WebAssembly, opens a socket, stores
//! cookies or data, runs timers or workers, decodes media or drives WebGL/WebGPU. Inside it:
//!
//! * [`sanitize`] parses with scripting off and copies the document through an allowlist of
//!   elements and attributes ([`SafeDoc`]); links keep only `http:`, `https:` and `mailto:`
//!   targets, pictures only inline raster ones ([`InlineResources`], `data:image/...`).
//! * [`css_sanitize`] keeps plain style rules and declarations that cannot fetch, animate or
//!   pin anything over the host's UI.
//! * [`pipeline`] runs the cascade, layout and paint offline ([`StaticHtmlDocument`]) and
//!   answers hit tests (the link under the pointer) and text selection.
//! * [`widget`] is [`StaticHtmlView`]: the document in a `WebSurface`, scrolled, selected and
//!   copied, its links reported to the host as actions and never followed.

mod colors;
pub mod css_sanitize;
pub mod images;
pub mod pipeline;
pub mod policy;
pub mod sanitize;
pub mod widget;

pub use pipeline::{PreparedHtml, StaticHtmlDocument, TextPos};
pub use policy::{ColorSchemeMode, InlineResources, StaticHtmlPolicy};
pub use sanitize::{safe_href, SafeDoc};
pub use widget::{StaticHtmlAction, StaticHtmlView, StaticHtmlViewRef, StaticHtmlViewWidgetRefExt};

/// Registers `StaticHtmlView` with the Splash VM, after `makepad_web_renderer::script_mod`
/// (whose `WebSurface` it draws through).
pub fn script_mod(vm: &mut makepad_widgets::ScriptVm) {
    widget::script_mod(vm);
}

#[cfg(test)]
mod tests;
