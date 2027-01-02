//! Core accessibility state, monotonic `@eN` reference table, untrusted text
//! sanitization, CAPTCHA/permission security detection, network ring buffer,
//! and `PageSession` metadata facade.
#![forbid(unsafe_code)]

use crate::fetch_worker::{DecodedPayload, FetchCompleted, FetchId, ResourceKind};
use crate::js_host::WebHost;
use crate::session::PageSession;
use crate::{ProfileId, ProfileTag, StorageNamespace};
use makepad_web_css::{FastMap, FastSet};
use makepad_web_dom::{Dom, ElementData, NodeId};
use makepad_web_net::Url;
use makepad_web_types::{
    AiGrantScope, AiLocator, AiNetworkEntry, AiPageState, AiPermissionPrompt, AiSecurityNotice, WebA11yRef,
    WebA11yRole, WebA11ySnapshot,
};
use std::collections::{HashMap, VecDeque};
use std::time::Instant;

pub use crate::a11y_diff::{format_node_json, format_node_line as format_node_compact};

pub(crate) const MAX_SNAPSHOT_HISTORY: usize = 4;
pub(crate) const MAX_NETWORK_LOG: usize = 256;
pub(crate) const MAX_URL_BYTES: usize = 512;

/// What an action in the tab `tab_id` of `profile` is authorized for.
pub fn grant_scope(profile: &ProfileId, tab_id: u64) -> AiGrantScope {
    let (StorageNamespace::Persistent(ProfileTag(context_id)) | StorageNamespace::Transient(context_id)) = profile.0;
    AiGrantScope { context_id, tab_id }
}

/// Stable per-document node key: `((doc_id & 0xffff_ffff) << 32) | dom_node_raw`.
#[inline]
pub(crate) fn stable_key(doc_id: u64, node: NodeId) -> u64 {
    ((doc_id & 0xffff_ffff) << 32) | u64::from(node.0.get())
}

#[derive(Clone, Debug)]
pub(crate) struct RefTarget {
    pub doc_id: u64,
    pub frame_doc: NodeId,
    pub iframe_el: Option<NodeId>,
    pub dom_node: NodeId,
    pub tag: String,
    pub role: WebA11yRole,
    pub is_captcha: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct SnapshotRecord {
    pub snapshot: WebA11ySnapshot,
    pub refs: HashMap<u32, RefTarget>,
    /// Next option in a snapshot scoped to one select. The snapshot pins the
    /// reference and DOM generation, so continuation cannot cross a mutation.
    pub next_option: usize,
}

/// Continuation for an AI snapshot rooted at a single HTML select. Pass
/// `root` as the next filter's root. The host checks it like any other ref.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OptionCursor {
    pub root: AiLocator,
    pub truncated_options: usize,
}

impl OptionCursor {
    /// If no row fit, retry with more room before advancing.
    pub fn from_snapshot(snapshot: &WebA11ySnapshot) -> Option<Self> {
        let [select] = snapshot.nodes.as_slice() else { return None };
        if select.tag != "select" || select.options.is_empty() || snapshot.omitted_nodes == 0 { return None; }
        Some(Self {
            root: AiLocator::Ref { ref_id: select.ref_id?, snapshot_id: Some(snapshot.snapshot_id) },
            truncated_options: snapshot.omitted_nodes,
        })
    }
}

struct NetStart {
    method: String,
    started: Instant,
}

/// Live references belong to the document's arena. A reused node slot gets a fresh number.
#[derive(Default)]
pub(crate) struct StableRefs {
    next: u32,
    by_node: FastMap<NodeId, WebA11yRef>,
}

impl StableRefs {
    pub(crate) fn assign_ref(&mut self, node: NodeId) -> WebA11yRef {
        *self.by_node.entry(node).or_insert_with(|| {
            self.next = self.next.saturating_add(1);
            WebA11yRef(self.next)
        })
    }

    pub(crate) fn lookup_ref(&self, node: NodeId) -> Option<WebA11yRef> {
        self.by_node.get(&node).copied()
    }

    pub(crate) fn forget_nodes(&mut self, freed: &FastSet<NodeId>) {
        if self.by_node.is_empty() { return; }
        for node in freed { self.by_node.remove(node); }
    }
}

impl WebHost {
    pub(crate) fn lookup_ref(&self, node: NodeId) -> Option<WebA11yRef> {
        self.stable_refs.borrow().lookup_ref(node)
    }
}

pub(crate) struct A11yState {
    next_snapshot_id: u64,
    /// Snapshots for assistive technology are numbered apart and never kept.
    next_os_snapshot_id: u64,
    /// What the last AI snapshot took to tell what shows.
    pub(crate) paint_work: crate::a11y_tree::PaintWork,
    /// Bounded ring of the last 4 snapshots for diff & ref lookup.
    pub(crate) history: VecDeque<SnapshotRecord>,
    /// Bounded ring of sanitized network entries.
    network_log: VecDeque<AiNetworkEntry>,
    next_net_id: u64,
    inflight_net_starts: HashMap<u64, NetStart>,
    /// Pending human-only permission prompts for this tab.
    pub(crate) pending_permissions: Vec<AiPermissionPrompt>,
}

impl Default for A11yState {
    fn default() -> Self {
        Self {
            next_snapshot_id: 1,
            next_os_snapshot_id: 1,
            paint_work: Default::default(),
            history: VecDeque::with_capacity(MAX_SNAPSHOT_HISTORY),
            network_log: VecDeque::with_capacity(MAX_NETWORK_LOG),
            next_net_id: 1,
            inflight_net_starts: HashMap::new(),
            pending_permissions: Vec::new(),
        }
    }
}

impl A11yState {
    pub(crate) fn on_document_installed(&mut self) {
        self.inflight_net_starts.clear();
        self.pending_permissions.clear();
    }

    pub(crate) fn alloc_snapshot_id(&mut self) -> u64 {
        let id = self.next_snapshot_id;
        self.next_snapshot_id = self.next_snapshot_id.saturating_add(1);
        id
    }

    pub(crate) fn alloc_os_snapshot_id(&mut self) -> u64 {
        let id = self.next_os_snapshot_id;
        self.next_os_snapshot_id = self.next_os_snapshot_id.saturating_add(1);
        id
    }

    pub(crate) fn push_snapshot(&mut self, record: SnapshotRecord) {
        if self.history.len() >= MAX_SNAPSHOT_HISTORY {
            self.history.pop_front();
        }
        self.history.push_back(record);
    }

    pub(crate) fn find_snapshot(&self, id: Option<u64>) -> Option<&SnapshotRecord> {
        match id {
            Some(want) => self.history.iter().rev().find(|r| r.snapshot.snapshot_id == want),
            None => self.history.back(),
        }
    }

    pub(crate) fn on_net_start(&mut self, fetch_id: FetchId, method: &str) {
        if self.inflight_net_starts.len() >= 1024 {
            self.inflight_net_starts.clear();
        }
        self.inflight_net_starts.insert(
            fetch_id.0,
            NetStart { method: sanitize_method(method), started: Instant::now() },
        );
    }

    pub(crate) fn on_net_complete(&mut self, done: &FetchCompleted, xhr_method: Option<&str>) {
        let start = self.inflight_net_starts.remove(&done.fetch_id.0);
        let duration_ms = start.as_ref().map_or(0, |s| s.started.elapsed().as_millis() as u64);
        let method = xhr_method
            .map(sanitize_method)
            .or_else(|| start.map(|s| s.method))
            .unwrap_or_else(|| "GET".to_string());
        let resource_kind = resource_kind_name(done.kind).to_string();
        let (url, status, mime, bytes, error) = match &done.result {
            Ok(DecodedPayload::Bytes { bytes, content_type, final_url, status, .. }) => (
                scrub_url(final_url),
                Some(*status),
                clean_mime(content_type.as_deref()),
                bytes.len(),
                None,
            ),
            Ok(DecodedPayload::ImageRgba { rgba, .. }) => {
                (scrub_url(&done.requested_url), Some(200), "image/rgba".to_string(), rgba.len(), None)
            }
            Ok(DecodedPayload::Svg { source, .. }) => {
                (scrub_url(&done.requested_url), Some(200), "image/svg+xml".to_string(), source.len(), None)
            }
            Ok(DecodedPayload::Font { sfnt_bytes }) => {
                (scrub_url(&done.requested_url), Some(200), "font/sfnt".to_string(), sfnt_bytes.len(), None)
            }
            Err(err) => (
                scrub_url(&done.requested_url),
                None,
                String::new(),
                0,
                Some(sanitize_untrusted(err, 160)),
            ),
        };
        let id = self.next_net_id;
        self.next_net_id = self.next_net_id.saturating_add(1);
        if self.network_log.len() >= MAX_NETWORK_LOG {
            self.network_log.pop_front();
        }
        self.network_log.push_back(AiNetworkEntry {
            id,
            method: method.into(),
            url,
            resource_kind: resource_kind.into(),
            status,
            mime: mime.into(),
            bytes,
            duration_ms,
            error,
        });
    }

    pub(crate) fn permission_notices(&self) -> Vec<AiSecurityNotice> {
        self.pending_permissions
            .iter()
            .map(|p| AiSecurityNotice::PermissionPromptPending {
                prompt_id: p.prompt_id,
                kind: p.kind.clone(),
                origin: sanitize_untrusted(&p.origin, 160).into(),
            })
            .collect()
    }
}

fn sanitize_method(method: &str) -> String {
    let trimmed = method.trim();
    if trimmed.is_empty() || trimmed.len() > 16 || !trimmed.bytes().all(|b| b.is_ascii_alphabetic()) {
        "GET".to_string()
    } else {
        trimmed.to_ascii_uppercase()
    }
}

fn clean_mime(ct: Option<&str>) -> String {
    let raw = ct.and_then(|s| s.split(';').next()).unwrap_or("").trim().to_ascii_lowercase();
    sanitize_untrusted(&raw, 64)
}

fn resource_kind_name(kind: ResourceKind) -> &'static str {
    match kind {
        ResourceKind::Document => "document",
        ResourceKind::Stylesheet { .. } => "stylesheet",
        ResourceKind::Font { .. } => "font",
        ResourceKind::Image { .. } => "image",
        ResourceKind::Script { .. } => "script",
        ResourceKind::Module { .. } => "module",
        ResourceKind::FrameDoc { .. } => "iframe",
        ResourceKind::FrameScript { .. } => "iframe-script",
        ResourceKind::FrameStylesheet { .. } => "iframe-stylesheet",
        ResourceKind::FrameLink { .. } => "iframe-link",
        ResourceKind::JsFetch { .. } => "fetch",
        ResourceKind::Xhr { .. } => "xhr",
        ResourceKind::Media { .. } => "media",
    }
}

/// Sanitizes untrusted web page text for safe inclusion in delimited AI snapshots/diffs:
/// - collapses ASCII whitespace (`\n`, `\r`, `\t`, etc.) into single spaces and trims ends,
/// - strips C0/C1 controls, Unicode BiDi override/isolate characters, and zero-width spoofers,
/// - escapes literal `<<<` / `>>>` so page content can never break delimiter framing,
/// - truncates cleanly at a UTF-8 char boundary within `max_bytes`.
pub fn sanitize_untrusted(s: &str, max_bytes: usize) -> String {
    if max_bytes == 0 {
        return String::new();
    }
    let mut cleaned = String::with_capacity(s.len().min(max_bytes));
    let mut prev_space = true;
    for ch in s.chars() {
        if is_stripped_spoof_or_control(ch) {
            continue;
        }
        if ch.is_ascii_whitespace() {
            if !prev_space {
                cleaned.push(' ');
                prev_space = true;
            }
            continue;
        }
        cleaned.push(ch);
        prev_space = false;
        if cleaned.len() > max_bytes { break; }
    }
    if cleaned.ends_with(' ') {
        cleaned.pop();
    }
    let escaped = if cleaned.contains("<<<") || cleaned.contains(">>>") {
        cleaned.replace("<<<", "«««").replace(">>>", "»»»")
    } else {
        cleaned
    };
    truncate_utf8(escaped, max_bytes)
}

/// Page text as assistive technology reads it: whole, with runs of white space as one space and
/// without control characters. Joiners and direction marks belong to the text.
pub(crate) fn spoken_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if ch.is_ascii_whitespace() {
            if !out.is_empty() && !out.ends_with(' ') { out.push(' '); }
        } else if !ch.is_control() && ch != '\u{feff}' {
            out.push(ch);
        }
    }
    if out.ends_with(' ') { out.pop(); }
    out
}

pub(crate) fn is_stripped_spoof_or_control(ch: char) -> bool {
    let cp = ch as u32;
    if ch.is_ascii_whitespace() {
        return false;
    }
    if cp < 0x20 || cp == 0x7f || (0x80..=0x9f).contains(&cp) {
        return true;
    }
    matches!(
        cp,
        0x00AD
            | 0x061C
            | 0x200B..=0x200F
            | 0x2028..=0x202E
            | 0x2060..=0x2069
            | 0xFE00..=0xFE0F
            | 0xFEFF
            | 0xE0000..=0xE007F
            | 0xE0100..=0xE01EF
    )
}

fn truncate_utf8(mut s: String, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s;
    }
    if max_bytes < 3 {
        let mut end = max_bytes;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
        return s;
    }
    let mut end = max_bytes - 3;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    s.push('…');
    s
}

/// Scrubs userinfo (`user:pass@`) from a parsed URL and bounds length.
pub fn scrub_url(url: &Url) -> String {
    sanitize_untrusted(&scrubbed_url(url), MAX_URL_BYTES)
}

/// A parsed URL without its userinfo.
pub(crate) fn scrubbed_url(url: &Url) -> String {
    if url.username().is_empty() && url.password().is_empty() {
        url.to_string()
    } else {
        let mut out = format!("{}:", url.scheme());
        if let Some(host) = url.host() {
            out.push_str("//");
            out.push_str(&host.to_string());
            if let Some(port) = url.port() {
                out.push(':');
                out.push_str(&port.to_string());
            }
        }
        out.push_str(url.path());
        if let Some(q) = url.query() {
            out.push('?');
            out.push_str(q);
        }
        if let Some(f) = url.fragment() {
            out.push('#');
            out.push_str(f);
        }
        out
    }
}

/// Scrubs userinfo from a raw URL string and bounds length.
pub fn scrub_url_str(raw: &str, max_bytes: usize) -> String {
    if let Ok(parsed) = Url::parse(raw) {
        return truncate_utf8(scrub_url(&parsed), max_bytes);
    }
    // Fallback authority scrub if URL failed full parsing.
    let cleaned = if let Some(scheme_end) = raw.find("://") {
        let rest = &raw[scheme_end + 3..];
        let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let auth = &rest[..auth_end];
        if let Some(at) = auth.rfind('@') {
            format!("{}{}{}", &raw[..scheme_end + 3], &auth[at + 1..], &rest[auth_end..])
        } else {
            raw.to_string()
        }
    } else {
        raw.to_string()
    };
    sanitize_untrusted(&cleaned, max_bytes)
}

/// The address an `href` leads to, when it is one to show.
pub(crate) fn link_target(raw: &str, base: &Url) -> Option<Url> {
    Url::parse_with_base(raw.trim(), base).ok().filter(|u| matches!(u.scheme(), "http" | "https" | "mailto" | "tel" | "about"))
}

/// Filters and scrubs an `href` value for safe exposure in snapshots.
pub(crate) fn sanitize_href(raw: &str, base: &Url) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("javascript:") || lower.starts_with("data:") || lower.starts_with("vbscript:") {
        return String::new();
    }
    match Url::parse_with_base(trimmed, base) {
        Ok(u) if matches!(u.scheme(), "http" | "https" | "mailto" | "tel" | "about") => {
            truncate_utf8(scrub_url(&u), 256)
        }
        Ok(_) => String::new(),
        Err(_) => sanitize_untrusted(trimmed, 256),
    }
}

/// Encodes `s` as a JSON string literal including surrounding quotes.
pub(crate) fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Detects whether `el` itself is a CAPTCHA / anti-bot challenge widget or container.
pub(crate) fn detect_captcha_node(dom: &Dom, el: NodeId) -> Option<&'static str> {
    let data = dom.element_data(el)?;
    detect_captcha_element(dom, el, data)
}

fn detect_captcha_element(dom: &Dom, el: NodeId, data: &ElementData) -> Option<&'static str> {
    let tag = data.tag.as_str();
    if tag == "altcha-widget" {
        return Some("altcha");
    }
    let id_lower = data.id().unwrap_or("").to_ascii_lowercase();
    let src_lower = data.attr("src").unwrap_or("").to_ascii_lowercase();
    let title_lower = data.attr("title").unwrap_or("").to_ascii_lowercase();
    let aria_lower = data.attr("aria-label").unwrap_or("").to_ascii_lowercase();
    let name_lower = data.attr("name").unwrap_or("").to_ascii_lowercase();

    let has_class_like = |needle: &str| {
        data.classes.iter().any(|c| c.to_ascii_lowercase().contains(needle))
            || id_lower.contains(needle)
    };

    if has_class_like("g-recaptcha")
        || has_class_like("recaptcha")
        || src_lower.contains("google.com/recaptcha")
        || src_lower.contains("recaptcha.net")
        || src_lower.contains("gstatic.com/recaptcha")
        || name_lower.contains("recaptcha")
    {
        return Some("recaptcha");
    }
    if has_class_like("h-captcha")
        || has_class_like("hcaptcha")
        || src_lower.contains("hcaptcha.com")
    {
        return Some("hcaptcha");
    }
    if has_class_like("cf-turnstile")
        || has_class_like("turnstile-wrapper")
        || has_class_like("challenge-running")
        || has_class_like("cf-challenge")
        || src_lower.contains("challenges.cloudflare.com")
    {
        return Some("cloudflare-turnstile");
    }
    if has_class_like("arkoselabs")
        || has_class_like("funcaptcha")
        || src_lower.contains("arkoselabs")
        || src_lower.contains("funcaptcha")
    {
        return Some("arkose");
    }
    if has_class_like("altcha") {
        return Some("altcha");
    }
    if has_class_like("geetest") || src_lower.contains("geetest") {
        return Some("geetest");
    }
    if has_class_like("datadome") || src_lower.contains("datadome") || src_lower.contains("captcha-delivery.com") {
        return Some("datadome");
    }
    if has_class_like("px-captcha") || has_class_like("perimeterx") || src_lower.contains("perimeterx") {
        return Some("perimeterx");
    }

    let check_phrase = |hay: &str| -> bool {
        hay.contains("i'm not a robot")
            || hay.contains("i am not a robot")
            || hay.contains("verify you are human")
            || hay.contains("prove you are human")
            || hay.contains("human verification")
    };
    if check_phrase(&title_lower) || check_phrase(&aria_lower) {
        return Some("human-verification");
    }
    if matches!(tag, "button" | "label" | "input" | "a") {
        let txt = dom.text_content(el).to_ascii_lowercase();
        if txt.len() <= 128 && check_phrase(&txt) {
            return Some("human-verification");
        }
    }
    None
}

/// Walks ancestors (crossing Shadow DOM hosts and optional enclosing `<iframe>`)
/// to determine whether `el` sits inside a detected CAPTCHA/anti-bot subtree.
pub(crate) fn detect_captcha_ancestor(
    dom: &Dom,
    el: NodeId,
    iframe_el: Option<NodeId>,
) -> Option<&'static str> {
    let mut cur = Some(el);
    let mut steps = 0usize;
    while let Some(n) = cur {
        steps += 1;
        if steps > makepad_web_dom::MAX_TREE_DEPTH {
            break;
        }
        if let Some(kind) = detect_captcha_node(dom, n) {
            return Some(kind);
        }
        cur = dom.parent(n).or_else(|| dom.shadow_host(n));
    }
    if let Some(ifr) = iframe_el {
        return detect_captcha_ancestor(dom, ifr, None);
    }
    None
}

/// Checks if an element looks like permission prompt UI while a human-only
/// permission prompt is pending on the tab.
pub(crate) fn match_pending_permission_ui<'a>(
    dom: &Dom,
    el: NodeId,
    pending: &'a [AiPermissionPrompt],
) -> Option<&'a AiPermissionPrompt> {
    let first = pending.first()?;
    let mut cur = Some(el);
    let mut steps = 0usize;
    while let Some(n) = cur {
        steps += 1;
        if steps > 16 {
            break;
        }
        if let Some(data) = dom.element_data(n) {
            let id = data.id().unwrap_or("").to_ascii_lowercase();
            let role = data.attr("role").unwrap_or("").to_ascii_lowercase();
            let has_perm_attr = data.attr("data-permission").is_some()
                || data.attr("data-permission-prompt").is_some()
                || id.contains("permission")
                || data.classes.iter().any(|c| c.to_ascii_lowercase().contains("permission"));
            if has_perm_attr {
                return Some(first);
            }
            if matches!(role.as_str(), "dialog" | "alertdialog") || data.is_html("dialog") {
                let txt = dom.text_content(n).to_ascii_lowercase();
                if txt.len() <= 512
                    && (txt.contains("permission")
                        || txt.contains(first.kind.as_str())
                        || txt.contains("allow") && (txt.contains("camera") || txt.contains("microphone") || txt.contains("location") || txt.contains("notification")))
                {
                    return Some(first);
                }
            }
        }
        cur = dom.parent(n).or_else(|| dom.shadow_host(n));
    }
    None
}

impl PageSession {
    pub(crate) fn record_net_complete(&mut self, done: &FetchCompleted) {
        let xhr_method = match done.kind {
            ResourceKind::Xhr { id, .. } => self.host.xhrs.method_of(id).map(str::to_string),
            _ => None,
        };
        self.a11y.on_net_complete(done, xhr_method.as_deref());
    }

    pub fn a11y_page_state(&self) -> AiPageState {
        let active = self.host.input.focus;
        let active_element_ref =
            active.and_then(|n| self.host.lookup_ref(n));
        let active_element_role =
            active.map(|n| crate::a11y_tree::compute_role(&self.host, self.host.page.doc, n));

        let mut security_notices = Vec::new();
        if let Some(rec) = self
            .a11y
            .history
            .back()
            .filter(|r| r.snapshot.doc_id == self.document)
        {
            for notice in &rec.snapshot.security_notices {
                if matches!(notice, AiSecurityNotice::CaptchaDetected { .. }) {
                    security_notices.push(notice.clone());
                }
            }
        } else {
            // Fast scan for CAPTCHA containers if no snapshot has been built yet.
            let dom = &self.host.page.dom;
            for n in dom.descendants(self.host.page.doc) {
                if let Some(kind) = detect_captcha_node(dom, n) {
                    security_notices.push(AiSecurityNotice::CaptchaDetected {
                        kind: kind.into(),
                        container_ref: self.host.lookup_ref(n),
                        message: format!("CAPTCHA / anti-bot challenge ({kind}) detected; human interaction required"),
                    });
                    break;
                }
            }
        }
        security_notices.extend(self.a11y.permission_notices());

        AiPageState {
            url: scrub_url_str(&self.url, MAX_URL_BYTES),
            title: sanitize_untrusted(&self.title, 256),
            loading: self.loading || self.pending.is_some(),
            ready_state: self.host.ready_state.as_str(),
            can_go_back: self.can_go_back(),
            can_go_forward: self.can_go_forward(),
            viewport: self.host.viewport,
            content_size: self.host.paint_tree.content_size,
            scroll: self.host.paint_tree.viewport_scroll,
            doc_id: self.document,
            dom_generation: self.host.page.dom.generation(),
            active_element_ref,
            active_element_role,
            dom_nodes: self.host.page.dom.node_count(),
            layout_boxes: self.host.paint_tree.nodes.len(),
            js_errors: self.host.js_errors,
            inflight_network: self.outstanding
                + self.host.pending_fetches.len()
                + self.host.xhrs.inflight_count()
                + usize::from(self.pending.is_some()),
            pending_permissions: self.a11y.pending_permissions.clone(),
            security_notices,
        }
    }

    pub fn a11y_network_tail(
        &self,
        limit: usize,
        only_errors: bool,
        since_id: Option<u64>,
    ) -> Vec<AiNetworkEntry> {
        let cap = limit.min(MAX_NETWORK_LOG);
        if cap == 0 {
            return Vec::new();
        }
        let filtered: Vec<AiNetworkEntry> = self
            .a11y
            .network_log
            .iter()
            .filter(|e| since_id.is_none_or(|min_id| e.id > min_id))
            .filter(|e| {
                !only_errors
                    || e.error.is_some()
                    || e.status.is_some_and(|code| code >= 400)
            })
            .cloned()
            .collect();
        if filtered.len() > cap {
            filtered[filtered.len() - cap..].to_vec()
        } else {
            filtered
        }
    }

    pub fn a11y_register_permission_prompt(&mut self, prompt: AiPermissionPrompt) {
        self.a11y.pending_permissions.retain(|p| p.prompt_id != prompt.prompt_id);
        self.a11y.pending_permissions.push(prompt);
    }

    pub fn a11y_clear_permission_prompt(&mut self, prompt_id: u64) {
        self.a11y.pending_permissions.retain(|p| p.prompt_id != prompt_id);
    }
}
