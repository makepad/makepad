use crate::{mcp, wt, Error};
use makepad_ai_services::wire::Risk;
use makepad_web_net::Url;
use makepad_web_runtime::{sanitize_untrusted, scrub_url_str};
use std::collections::BTreeSet;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tainted<T>(pub(crate) T);

impl<T> Tainted<T> {
    pub fn untrusted(&self) -> &T { &self.0 }
}

impl Tainted<String> {
    pub fn text(raw: &str) -> Self { Self(sanitize_untrusted(raw, raw.len())) }
    pub fn url(raw: &str) -> Self { Self::text(&scrub_url_str(raw, raw.len())) }

    pub fn marked(&self) -> String {
        format!("<<<UNTRUSTED_WEB_PAGE_DATA>>>\n{}\n<<<END_UNTRUSTED_WEB_PAGE_DATA>>>", self.0)
    }
}

/// Matches exact canonical host names. An explicit empty allowlist denies all
/// remote navigation. Endpoint checks after DNS remain the browser's job.
#[derive(Clone, Default, Debug)]
pub struct EgressPolicy {
    pub allow: Option<BTreeSet<String>>,
    pub deny: BTreeSet<String>,
}

impl EgressPolicy {
    pub fn check(&self, url: &str) -> Result<(), Error> {
        if url == "about:blank" { return Ok(()); }
        if !mcp::allowed_url(url) { return Err(Error::Denied); }
        let url = Url::parse(url).map_err(|_| Error::Denied)?;
        let host = url.host().ok_or(Error::Denied)?.to_string();
        let host = host.trim_end_matches('.');
        if self.deny.contains(host) || self.allow.as_ref().is_some_and(|set| !set.contains(host)) {
            return Err(Error::Denied);
        }
        Ok(())
    }

    /// Page labels are untrusted. A benign-looking button can submit a form,
    /// trigger a download or make a payment through an event handler.
    pub fn risk(&self, grant: &wt::AiActionGrant) -> Result<Risk, Error> {
        use wt::AiBrowserAction::*;
        self.check(&grant.url)?;
        if let Some(target) = &grant.target {
            let dest = &target.leads_to;
            if !dest.is_empty() && !(matches!(grant.action, SelectOption { .. }) && dest.starts_with("option ")) {
                self.check(dest)?;
                return Ok(Risk::Destructive);
            }
            if target.protected { return Ok(Risk::Destructive); }
        }
        Ok(match grant.action {
            Hover { .. } | Focus { .. } | ScrollIntoView { .. } | ScrollBy { .. } => Risk::Act,
            _ => Risk::Destructive,
        })
    }
}
