//! Link gestures, transport labels and the native page's hover status.
#![forbid(unsafe_code)]

use std::net::{Ipv4Addr, Ipv6Addr};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PageSecurity {
    #[default]
    Local,
    Https,
    Http,
    Loopback,
}

impl PageSecurity {
    pub fn label(self) -> &'static str {
        match self {
            Self::Https => "HTTPS (encrypted transport)",
            Self::Http => "Unencrypted connection (HTTP)",
            Self::Loopback => "Local connection (HTTP)",
            Self::Local => "Local page",
        }
    }
}

/// The cookie host of a serialized web URL. Preserve brackets on IPv6 hosts,
/// just as the cookie jar does, and exclude both credentials and port.
pub fn http_host(url: &str) -> Option<&str> {
    let (scheme, rest) = url.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?.rsplit('@').next()?;
    let host = if authority.starts_with('[') {
        &authority[..=authority.find(']')?]
    } else {
        authority.split(':').next()?
    };
    (!host.is_empty()).then_some(host)
}

pub fn classify_url_security(url: &str) -> PageSecurity {
    let Some(host) = http_host(url) else { return PageSecurity::Local };
    if url.get(..8).is_some_and(|s| s.eq_ignore_ascii_case("https://")) { return PageSecurity::Https }
    let name = host.trim_end_matches('.');
    if name.eq_ignore_ascii_case("localhost") || name.to_ascii_lowercase().ends_with(".localhost")
        || name.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_loopback())
        || name.trim_matches(['[', ']']).parse::<Ipv6Addr>().is_ok_and(|ip| ip.is_loopback())
    {
        PageSecurity::Loopback
    } else {
        PageSecurity::Http
    }
}

pub fn modifier_link_open(hovered_url: Option<&str>, button_is_middle: bool,
    primary_mod_held: bool, shift_held: bool) -> Option<(String, bool)> {
    if !button_is_middle && !primary_mod_held { return None }
    let url = hovered_url?;
    http_host(url)?;
    Some((url.to_owned(), shift_held))
}

pub fn hover_label(url: &str) -> String {
    if let Some((end, _)) = url.char_indices().nth(95) {
        if url[end..].chars().nth(1).is_some() {
            return format!("{}…", &url[..end]);
        }
    }
    url.to_owned()
}

impl crate::App {
    pub(crate) fn escape_omnibox(&mut self, cx: &mut makepad_widgets::Cx) {
        use makepad_widgets::*;
        self.focus_omnibox_pending = false;
        self.focus_retries = 0;
        self.hide_suggestions(cx);
        let url = self.with_webview(cx, |_, w| crate::theme::shown_url_for(&w.active_info().url)).unwrap_or_default();
        self.ui.text_input(cx, ids!(omnibox)).set_text(cx, &url);
        self.omnibox_focused = false;
        self.sync_omnibox_chrome(cx);
        self.with_webview(cx, |cx, w| w.focus(cx));
    }
}
