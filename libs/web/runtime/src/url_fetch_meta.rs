#![forbid(unsafe_code)]
//! CSS Values 5 §4.5.4 request URL modifiers on the fetches CSS starts: `cross-origin()`,
//! `referrer-policy()` and `integrity()` of an image, `@import`, `@font-face` source or SVG
//! filter document, plus the style sheet a URL was written in (its referrer).
//!
//! The page registers a [`ResourceFetchOverride`] under the [`ResourceOverrideKey`] of a load
//! before queueing it; [`super::FetchPool::submit_with_meta`] takes it off the map and applies
//! it, so the job and its metadata leave with the request's own mode, credentials, referrer
//! and integrity metadata. The integrity check runs on the worker, on the response bytes,
//! before any decoding (W3C SRI §3.3.5).

use super::{FetchJob, ResourceKind};
use crate::session_ext::CorsSetting;
use makepad_web_css::{UrlCrossOrigin, UrlRequestSpec};
use makepad_web_net::{FetchMetadata, ReferrerPolicy, RequestMode, Url};

/// The load an override belongs to. Style sheets key on their URL too: two `@import`s of one
/// `<style>` share their slot and depth.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ResourceOverrideKey {
    Image(u64),
    Font(u64),
    Module(u64),
    Script(u64),
    Stylesheet(usize, u8, String),
    /// A script's `fetch()`, by its promise's id.
    JsFetch(u64),
}

impl ResourceOverrideKey {
    pub(crate) fn of(kind: ResourceKind, url: &Url) -> Option<Self> {
        match kind {
            ResourceKind::Image { key, .. } => Some(Self::Image(key)),
            ResourceKind::Font { face_id } => Some(Self::Font(face_id)),
            ResourceKind::Script { script_id } => Some(Self::Script(script_id)),
            ResourceKind::Module { url_id, .. } => Some(Self::Module(url_id)),
            ResourceKind::Stylesheet { slot, depth } => Some(Self::Stylesheet(slot, depth, url.to_string())),
            ResourceKind::JsFetch { fetch_id, .. } => Some(Self::JsFetch(fetch_id.0)),
            _ => None,
        }
    }
}

/// What a URL's request modifiers and its style sheet change about the request.
#[derive(Clone, Debug, Default)]
pub(crate) struct ResourceFetchOverride {
    /// `cross-origin()`: the request's mode and credentials mode.
    pub cors: Option<CorsSetting>,
    /// The external style sheet the URL was written in: the request's referrer.
    pub referrer_url: Option<Url>,
    /// `referrer-policy()`, over the document's.
    pub referrer_policy: Option<ReferrerPolicy>,
    /// `integrity()` metadata the response must match.
    pub integrity: Option<String>,
}

/// Integrity metadata and whether the request's mode determines eligibility.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct IntegrityCheck {
    pub metadata: String,
    pub author_cors: bool,
}

impl IntegrityCheck {
    pub(crate) fn eligibility_mode(&self, job_mode: RequestMode) -> RequestMode {
        if self.author_cors { job_mode } else { RequestMode::NoCors }
    }
}

impl ResourceFetchOverride {
    pub(crate) fn for_link(e: &makepad_web_dom::ElementData) -> Option<Self> {
        if !e.is_html("link") { return None; }
        let modifiers = Self {
            cors: e.attr("crossorigin").map(|v| CorsSetting::from_attr(Some(v))),
            referrer_policy: e.attr("referrerpolicy").and_then(ReferrerPolicy::parse_token),
            integrity: e.attr("integrity").filter(|s| !s.trim().is_empty()).map(str::to_owned),
            ..Self::default()
        };
        (!modifiers.is_empty()).then_some(modifiers)
    }

    /// The request a `url()` with `spec`'s modifiers makes, written in a sheet whose URL is
    /// `referrer_url` (`None` for the document's own sheets and inline styles).
    pub(crate) fn from_spec(spec: Option<&UrlRequestSpec>, referrer_url: Option<Url>) -> Self {
        let Some(spec) = spec else { return Self { referrer_url, ..Self::default() } };
        Self {
            cors: spec.cross_origin.map(|c| match c {
                UrlCrossOrigin::Anonymous => CorsSetting::Anonymous,
                UrlCrossOrigin::UseCredentials => CorsSetting::UseCredentials,
            }),
            referrer_url,
            referrer_policy: spec.referrer_policy.as_deref().and_then(ReferrerPolicy::parse_token),
            integrity: spec.integrity.clone(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.cors.is_none() && self.referrer_url.is_none() && self.referrer_policy.is_none() && self.integrity.is_none()
    }

    /// Requests that differ here never share a response: their credentials, referrer or
    /// integrity verdict may differ (CSS Values 5 §4.5.4). A request whose only difference
    /// is the sheet it came from (its referrer) shares the plain request's entry: one fetch
    /// per resolved URL; the fetch itself still carries that referrer.
    pub(crate) fn cache_key(&self) -> String {
        if self.cors.is_none() && self.referrer_policy.is_none() && self.integrity.is_none() {
            return String::new();
        }
        format!(
            "{}|{:?}|{}|{}",
            self.cors.map_or(0, cors_index),
            self.referrer_policy,
            self.integrity.as_deref().unwrap_or("\u{1}"),
            self.referrer_url.as_ref().map(Url::to_string).unwrap_or_default()
        )
    }

    /// Applies the override to a job about to queue; returns the integrity metadata the
    /// worker checks.
    pub(crate) fn apply(self, job: &mut FetchJob, meta: &mut FetchMetadata) -> Option<IntegrityCheck> {
        if let Some(cors) = self.cors {
            (job.mode, job.credentials) = cors.mode_and_credentials();
        }
        if let Some(referrer) = self.referrer_url {
            meta.referrer = Some(referrer);
        }
        if let Some(policy) = self.referrer_policy {
            meta.referrer_policy = policy;
        }
        self.integrity.map(|metadata| IntegrityCheck {
            metadata,
            author_cors: self.cors.is_some() || !matches!(job.kind, ResourceKind::Font { .. }),
        })
    }
}

fn cors_index(cors: CorsSetting) -> u8 {
    match cors {
        CorsSetting::NoCors => 1,
        CorsSetting::Anonymous => 2,
        CorsSetting::UseCredentials => 3,
    }
}

pub(crate) use crate::sri::check_integrity;
