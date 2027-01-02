//! Semantic AI action locator resolution, stale-ref and security gates, authorization grants,
//! direct `PageSession` action dispatch, and single-turn batch executor.
//!
//! An AI's action runs on a grant. [`PageSession::a11y_grant`] finds what each action would reach,
//! for the host to show the person, and [`PageSession::a11y_execute_granted`] finds it again right
//! before it acts. It acts on that very element, or not at all. The page's own handlers run between
//! the steps of an action, so each step looks again at what the grant was given for.
#![forbid(unsafe_code)]

use crate::a11y::{
    detect_captcha_ancestor, grant_scope, match_pending_permission_ui, sanitize_untrusted, scrubbed_url, MAX_URL_BYTES,
};
use crate::a11y_diff::compute_diff;
use crate::a11y_tree::{
    compute_role, full_name, is_contenteditable, is_hit_at, is_protected_field, layout_iframe_doc, node_bounds_and_clip,
    probe_hit_point, LabelIndex,
};
use crate::cssom_runtime::{scroll_node_into_view, ScrollAlign};
use crate::dom_adapter::{is_checked, is_disabled, is_link};
use crate::events_js::EventInit;
use crate::form_build::{input_type, is_range, is_text_control, options, range_params, SelectOption};
use crate::interaction::{form_owner, is_submit_button, pick_radio, set_checked};
use crate::selector_query::parse_query_selector;
use crate::session::{Events, PageSession};
use crate::tree_build::layout_id;
use crate::RuntimeEvent;
use makepad_web_css::Overflow;
use makepad_web_dom::NodeId;
use makepad_web_net::Url;
use makepad_web_types::{
    AiActionError, AiActionGrant, AiActionResult, AiBatchItemResult, AiBatchResult, AiBrowserAction,
    AiGrantScope, AiGrantTarget, AiLocator, AiScrollAlign, Point, Rect, TextMeasurer, WebA11yFilter,
    WebA11yRef, WebA11yRole, WebA11yToggle, WebInputEvent,
};
use std::collections::HashMap;
use std::num::NonZeroU32;

pub(crate) struct ResolvedTarget {
    pub ref_id: Option<WebA11yRef>,
    pub frame_doc: NodeId,
    pub iframe_el: Option<NodeId>,
    pub dom_node: NodeId,
    pub role: WebA11yRole,
    pub is_captcha: bool,
}

/// What an action is for: the steps it is made of take nothing else.
#[derive(Clone, Copy)]
struct Order<'a> {
    action: &'a AiBrowserAction,
    /// What a person allowed. Assistive technology acts for that person and has none.
    grant: Option<&'a AiActionGrant>,
    target: &'a ResolvedTarget,
}

/// Above any page: a button let go of here presses nothing.
const OFF_PAGE: f32 = -1.0e7;

fn map_scroll_align(align: AiScrollAlign) -> ScrollAlign {
    match align {
        AiScrollAlign::Start => ScrollAlign::Start,
        AiScrollAlign::Nearest => ScrollAlign::Nearest,
        AiScrollAlign::Center => ScrollAlign::Center,
        AiScrollAlign::End => ScrollAlign::End,
    }
}

fn default_key_code(key: &str) -> String {
    match key {
        "Enter" | "Escape" | "Tab" | "Backspace" | "Delete" | "ArrowUp" | "ArrowDown"
        | "ArrowLeft" | "ArrowRight" | "Home" | "End" | "PageUp" | "PageDown" => key.into(),
        " " => "Space".into(),
        k if k.len() == 1 && k.as_bytes()[0].is_ascii_alphabetic() => format!("Key{}", k.to_ascii_uppercase()),
        k if k.len() == 1 && k.as_bytes()[0].is_ascii_digit() => format!("Digit{k}"),
        _ => String::new(),
    }
}

fn target_label(r: Option<WebA11yRef>, role: WebA11yRole) -> String {
    match r {
        Some(rf) => format!("{} ({})", rf.format_tag(), role.as_str()),
        None => role.as_str().to_string(),
    }
}

fn stale_err(ref_id: WebA11yRef, reason: &str, snap_gen: u64, cur_gen: u64) -> AiActionError {
    AiActionError::StaleElementRef {
        ref_id: ref_id.format_tag(),
        reason: reason.into(),
        snapshot_generation: snap_gen,
        current_generation: cur_gen,
    }
}

fn captcha_err(kind: &str) -> AiActionError {
    AiActionError::CaptchaDetected {
        kind: kind.into(),
        message: "automated interaction with CAPTCHA / anti-bot widgets is forbidden; human interaction required".into(),
    }
}

fn not_authorized(detail: impl Into<String>) -> AiActionError {
    AiActionError::NotAuthorized { detail: detail.into() }
}

/// Recognize a single literal location assignment/call without running page
/// code. Expressions, escape sequences and computed handlers stay unknown.
fn literal_location(handler: &str) -> Option<&str> {
    let handler = handler.trim().trim_end_matches(';').trim_end();
    let handler = handler.strip_suffix("return false").map_or(handler, |s| s.trim_end().trim_end_matches(';').trim_end());
    let location = handler.strip_prefix("window.").or_else(|| handler.strip_prefix("document."))
        .unwrap_or(handler).strip_prefix("location")?.trim_start();
    let value = match location.strip_prefix(".assign").or_else(|| location.strip_prefix(".replace")) {
        Some(args) => args.trim_start().strip_prefix('(')?.strip_suffix(')')?,
        None => location.strip_prefix(".href").unwrap_or(location).trim_start().strip_prefix('=')?,
    }.trim();
    let quote = value.chars().next().filter(|c| matches!(c, '\'' | '"'))?;
    let url = value.strip_prefix(quote)?.strip_suffix(quote)?;
    (!url.contains([quote, '\\', '\n', '\r'])).then_some(url)
}

/// Whether `action` is for a control that has to be enabled.
fn needs_enabled(action: &AiBrowserAction) -> bool {
    !matches!(action, AiBrowserAction::Hover { .. } | AiBrowserAction::ScrollIntoView { .. } | AiBrowserAction::ScrollBy { .. })
}

/// Whether the control `action` is for has the focus afterwards.
fn gives_focus(action: &AiBrowserAction) -> bool {
    matches!(action, AiBrowserAction::Click { .. } | AiBrowserAction::DoubleClick { .. } | AiBrowserAction::Focus { .. }
        | AiBrowserAction::TypeText { .. } | AiBrowserAction::ClearAndFill { .. } | AiBrowserAction::PressKey { .. })
}

impl PageSession {
    pub fn a11y_execute(
        &mut self, action: &AiBrowserAction, measurer: &mut dyn TextMeasurer,
    ) -> (Result<AiActionResult, AiActionError>, Vec<RuntimeEvent>) {
        let mut events = Vec::new();
        let res = self.execute_one_action(action, None, measurer, &mut events);
        (res, events)
    }

    /// What each action would reach in the page as it is now. An action without a target acts on
    /// the focus, which is where the actions before it leave it.
    pub fn a11y_grant(
        &mut self, actions: &[AiBrowserAction], scope: AiGrantScope, measurer: &mut dyn TextMeasurer,
    ) -> Vec<Result<AiActionGrant, AiActionError>> {
        self.flush_layout_if_dirty(measurer);
        let mut focus = self.host.input.focus;
        let mut labels = HashMap::new();
        actions.iter().map(|action| {
            if matches!(action.locator(), Some(AiLocator::Part { .. })) {
                return Err(AiActionError::InvalidLocator { detail: "parts are for assistive technology".into() });
            }
            let target = match action.locator() {
                Some(locator) => Some(self.resolve_locator(locator, measurer)?),
                None => self.aim_at_focus(action, focus)?,
            };
            if let Some(t) = &target {
                self.security_gate(t, false)?;
                if gives_focus(action) { focus = Some(t.dom_node); }
            }
            Ok(AiActionGrant {
                scope, doc_incarnation: self.host.page.dom.dom_id(), url: self.url.clone(), action: action.clone(),
                target: target.map(|t| self.describe_target(action, &t, &mut labels)),
            })
        }).collect()
    }

    /// Does what `grant` allows, if it still reaches what it was given for.
    pub fn a11y_execute_granted(
        &mut self, grant: &AiActionGrant, scope: AiGrantScope, measurer: &mut dyn TextMeasurer,
    ) -> (Result<AiActionResult, AiActionError>, Vec<RuntimeEvent>) {
        let mut events = Vec::new();
        let res = self.check_grant(grant, scope)
            .and_then(|()| self.execute_one_action(&grant.action, Some(grant), measurer, &mut events));
        (res, events)
    }

    fn check_grant(&self, grant: &AiActionGrant, scope: AiGrantScope) -> Result<(), AiActionError> {
        if grant.scope != scope { return Err(not_authorized("it was authorized for another tab or profile")); }
        if grant.doc_incarnation != self.host.page.dom.dom_id() { return Err(not_authorized("the page has been replaced")); }
        if grant.url != self.url { return Err(not_authorized("the page has gone to another address")); }
        if self.pending.is_some() { return Err(not_authorized("the page is being replaced")); }
        Ok(())
    }

    /// `labels` keeps what the names of a document are made from, while that stays as it is.
    fn describe_target(&self, action: &AiBrowserAction, t: &ResolvedTarget, labels: &mut HashMap<NodeId, LabelIndex>) -> AiGrantTarget {
        let dom = &self.host.page.dom;
        let data = dom.element_data(t.dom_node);
        AiGrantTarget {
            frame_id: t.frame_doc.0.get(), node: t.dom_node.0.get(),
            node_gen: dom.handle(t.dom_node).map_or(u32::MAX, |h| h.gen),
            role: t.role, name: full_name(&self.host, t.dom_node, t.role, labels).into(),
            leads_to: self.leads_to(action, t),
            protected: data.is_some_and(|d| is_protected_field(d, t.role)),
        }
    }

    /// Fails when `target` is no longer what `grant` was given for.
    fn check_target(&self, grant: &AiActionGrant, target: Option<&ResolvedTarget>) -> Result<(), AiActionError> {
        let mut reached = target.map(|t| self.describe_target(&grant.action, t, &mut HashMap::new()));
        if reached == grant.target { return Ok(()); }
        if let (Some(a), Some(b), Some(t)) = (&grant.target, &mut reached, target) {
            // The text in an editable element is its name too, and changes as it is typed.
            if matches!(grant.action, AiBrowserAction::TypeText { .. } | AiBrowserAction::ClearAndFill { .. }) && t.role.is_text_input()
                && self.host.input.focus == Some(t.dom_node) && self.host.page.dom.element_data(t.dom_node).is_some_and(is_contenteditable)
            {
                b.name.clone_from(&a.name);
                if a == b { return Ok(()); }
            }
        }
        Err(not_authorized(match (&grant.target, &reached) {
            (Some(a), Some(b)) if (a.node, a.node_gen) != (b.node, b.node_gen) => "its target is now another element",
            (Some(a), Some(b)) if a.frame_id != b.frame_id => "its target is now in another frame",
            (Some(_), Some(_)) => "its target has changed",
            _ => "the focus has moved",
        }))
    }

    /// Fails when the page's handlers have made something else of what `order` was granted for
    /// since its last step. `at` is the element the step is on: the target, or the option picked in it.
    fn recheck(&mut self, order: Order<'_>, at: NodeId, measurer: &mut dyn TextMeasurer) -> Result<(), AiActionError> {
        let Some(grant) = order.grant else { return Ok(()) };
        self.check_grant(grant, grant.scope)?;
        self.flush_layout_if_dirty(measurer);
        let (dom, dom_node) = (&self.host.page.dom, order.target.dom_node);
        if ![dom_node, at].into_iter().all(|n| dom.element_data(n).is_some() && self.host.is_in_active_doc(n)) {
            return Err(not_authorized("its target has left the page"));
        }
        let frame_doc = self.host.owner_document(dom_node);
        let iframe_el = self.host.frames.frame_of_doc(frame_doc);
        let now = ResolvedTarget {
            ref_id: order.target.ref_id, frame_doc, iframe_el, dom_node, role: compute_role(&self.host, frame_doc, dom_node),
            is_captcha: detect_captcha_ancestor(dom, dom_node, iframe_el).is_some(),
        };
        self.security_gate(&now, needs_enabled(order.action))?;
        self.check_target(grant, Some(&now))?;
        match order.action {
            AiBrowserAction::SelectOption { value, label, index, .. } if at != dom_node
                && self.picked_aria_option(&now, value.as_deref(), label.as_deref(), *index) != Some(at) => Err(not_authorized("its option has changed")),
            _ => Ok(()),
        }
    }

    /// Where `action` would take the person: the address of the link or the form it sets off, or the
    /// option it picks.
    fn leads_to(&self, action: &AiBrowserAction, t: &ResolvedTarget) -> String {
        let (dom, node) = (&self.host.page.dom, t.dom_node);
        let enters = match action {
            AiBrowserAction::SelectOption { value, label, index, .. } => {
                let (value, label) = (value.as_deref(), label.as_deref());
                let picked = if let Some(option) = self.picked_option(node, value, label, *index) {
                    format!("{} ({})", option.label, option.value)
                } else if let Some(option) = self.picked_aria_option(t, value, label, *index) {
                    if let Some(url) = self.activation_url(option, t.frame_doc, false) { return url; }
                    dom.text_content(option)
                } else {
                    return String::new();
                };
                return format!("option {}", sanitize_untrusted(&picked, MAX_URL_BYTES));
            }
            AiBrowserAction::TypeText { submit, .. } | AiBrowserAction::ClearAndFill { submit, .. } => *submit,
            AiBrowserAction::PressKey { key, .. } => key == "Enter",
            _ => false,
        };
        self.activation_url(node, t.frame_doc, enters).unwrap_or_default()
    }

    fn activation_url(&self, node: NodeId, frame_doc: NodeId, enters: bool) -> Option<String> {
        let dom = &self.host.page.dom;
        let root = dom.subtree_root(node);
        let mut button = None;
        let direct = std::iter::once(node).chain(dom.ancestors(node)).find_map(|n| {
            let data = dom.element_data(n)?;
            let semantic = matches!(compute_role(&self.host, frame_doc, n), WebA11yRole::Link | WebA11yRole::Option);
            if semantic {
                if let Some(url) = data.attr("onclick").and_then(literal_location) { return Some(url); }
                if let Some(url) = data.attr("href").or_else(|| data.attr("formaction")) { return Some(url); }
            }
            if is_link(data) { return data.attr("href"); }
            if button.is_none() && is_submit_button(data) { button = Some(n); }
            None
        });
        let address = direct.or_else(|| {
            if button.is_none() && !enters { return None; }
            // Enter in a field goes through the form's first submit button.
            let form = form_owner(dom, root, button.unwrap_or(node))?;
            let submitter = button.or_else(|| dom.descendants(root)
                .find(|&n| dom.element_data(n).is_some_and(is_submit_button) && form_owner(dom, root, n) == Some(form)));
            submitter.and_then(|s| dom.get_attr(s, "formaction")).or_else(|| dom.get_attr(form, "action"))
        })?;
        Some(Url::parse_with_base(address.trim(), &self.host.document_base(frame_doc)).map_or_else(
            |_| sanitize_untrusted(address, MAX_URL_BYTES), |url| scrubbed_url(&url)))
    }

    pub fn a11y_execute_batch(
        &mut self, actions: &[AiBrowserAction], stop_on_error: bool, stop_on_navigation: bool,
        return_diff: bool, measurer: &mut dyn TextMeasurer,
    ) -> (AiBatchResult, Vec<RuntimeEvent>) {
        let base_snap = return_diff.then(|| self.a11y.history.back().map(|r| r.snapshot.clone())).flatten();
        let mut events = Vec::new();
        let mut results = Vec::with_capacity(actions.len());
        let (mut completed, mut stopped_early, mut navigated) = (0usize, false, false);
        let scope = grant_scope(&self.host.config.profile_id, 0);

        for (index, grant) in self.a11y_grant(actions, scope, measurer).into_iter().enumerate() {
            let outcome = grant.and_then(|grant| {
                let (outcome, changes) = self.a11y_execute_granted(&grant, scope, measurer);
                events.extend(changes);
                outcome
            });
            let mut stop_now = false;
            match &outcome {
                Ok(res) => {
                    completed += 1;
                    if res.navigated {
                        navigated = true;
                        stop_now = stop_on_navigation && index + 1 < actions.len();
                    }
                }
                Err(_) => {
                    stop_now = stop_on_error && index + 1 < actions.len();
                }
            }
            results.push(AiBatchItemResult { index, outcome });
            if stop_now { stopped_early = true; break; }
        }
        let diff = return_diff.then(|| {
            let next = self.a11y_snapshot(&WebA11yFilter::default(), measurer);
            compute_diff(base_snap.as_ref(), &next)
        });
        (AiBatchResult { results, completed, stopped_early, navigated, diff }, events)
    }

    #[cfg(test)]
    pub(crate) fn resolve_locator_target(
        &mut self, loc: &AiLocator, require_enabled: bool, measurer: &mut dyn TextMeasurer,
    ) -> Result<ResolvedTarget, AiActionError> {
        let target = self.resolve_locator(loc, measurer)?;
        self.security_gate(&target, require_enabled)?;
        Ok(target)
    }

    pub(crate) fn resolve_locator(
        &mut self, loc: &AiLocator, measurer: &mut dyn TextMeasurer,
    ) -> Result<ResolvedTarget, AiActionError> {
        match loc {
            AiLocator::Ref { ref_id, snapshot_id } => {
                let cur_gen = self.host.page.dom.generation();
                let Some(record) = self.a11y.find_snapshot(*snapshot_id) else {
                    return Err(stale_err(*ref_id, "no matching snapshot; call a11y_snapshot first", 0, cur_gen));
                };
                let (snap_doc, snap_gen, snap_id) = (record.snapshot.doc_id, record.snapshot.dom_generation, record.snapshot.snapshot_id);
                if snap_doc != self.document {
                    return Err(stale_err(*ref_id, "document navigated since snapshot", snap_gen, cur_gen));
                }
                let Some(t) = record.refs.get(&ref_id.0).cloned() else {
                    return Err(AiActionError::ElementNotFound { detail: format!("ref {} not in snapshot {snap_id}", ref_id.format_tag()) });
                };
                if t.doc_id != self.document {
                    return Err(stale_err(*ref_id, "ref target belongs to previous document", snap_gen, cur_gen));
                }
                if self.host.lookup_ref(t.dom_node) != Some(*ref_id) {
                    return Err(stale_err(*ref_id, "element no longer exists", snap_gen, cur_gen));
                }
                if snap_gen != cur_gen {
                    return Err(stale_err(*ref_id, "DOM mutated since snapshot", snap_gen, cur_gen));
                }
                let dom = &self.host.page.dom;
                let connected = dom.is_connected(t.frame_doc, t.dom_node)
                    && t.iframe_el.is_none_or(|ifr| dom.is_connected(self.host.page.doc, ifr));
                if !connected {
                    return Err(stale_err(*ref_id, "element detached from document", snap_gen, cur_gen));
                }
                let cur_tag = dom.element_data(t.dom_node).map(|e| e.tag.to_ascii_lowercase()).unwrap_or_default();
                let cur_role = compute_role(&self.host, t.frame_doc, t.dom_node);
                if cur_tag != t.tag || cur_role != t.role {
                    return Err(stale_err(*ref_id, "element tag or role changed since snapshot", snap_gen, cur_gen));
                }
                Ok(ResolvedTarget { ref_id: Some(*ref_id), frame_doc: t.frame_doc, iframe_el: t.iframe_el, dom_node: t.dom_node, role: cur_role, is_captcha: t.is_captcha })
            }
            AiLocator::Part { stable_key, doc_id, dom_generation } => {
                let (dom, cur_gen) = (&self.host.page.dom, self.host.page.dom.generation());
                let stale = |reason: &str| AiActionError::StaleElementRef {
                    ref_id: "part".into(), reason: reason.into(), snapshot_generation: *dom_generation, current_generation: cur_gen,
                };
                if *doc_id != self.document || stable_key >> 32 != doc_id & 0xffff_ffff {
                    return Err(stale("document navigated since snapshot"));
                }
                if *dom_generation != cur_gen { return Err(stale("DOM mutated since snapshot")); }
                // A text part acts through the element it is in.
                let element = NonZeroU32::new(*stable_key as u32).map(NodeId)
                    .and_then(|n| if dom.element_data(n).is_some() { Some(n) } else { dom.parent(n).or_else(|| dom.shadow_host(n)) });
                let Some(dom_node) = element.filter(|&n| dom.element_data(n).is_some() && self.host.is_in_active_doc(n)) else {
                    return Err(stale("element no longer exists"));
                };
                let frame_doc = self.host.owner_document(dom_node);
                let iframe_el = self.host.frames.frame_of_doc(frame_doc);
                Ok(ResolvedTarget {
                    ref_id: self.host.lookup_ref(dom_node), frame_doc, iframe_el, dom_node,
                    role: compute_role(&self.host, frame_doc, dom_node),
                    is_captcha: detect_captcha_ancestor(dom, dom_node, iframe_el).is_some(),
                })
            }
            AiLocator::Css { selector, nth } => {
                let query = parse_query_selector(selector).map_err(|()| AiActionError::InvalidLocator { detail: format!("invalid CSS selector: {selector}") })?;
                let (doc, dom) = (self.host.page.doc, &self.host.page.dom);
                let matches = query.matcher(&self.host, None, doc, None);
                let Some(node) = dom.descendants(doc).filter(|&n| matches(n)).nth(*nth)
                else {
                    return Err(AiActionError::ElementNotFound { detail: format!("CSS selector '{selector}' (nth={nth}) matched nothing") });
                };
                Ok(ResolvedTarget {
                    ref_id: self.host.lookup_ref(node),
                    frame_doc: doc, iframe_el: None, dom_node: node,
                    role: compute_role(&self.host, doc, node),
                    is_captcha: detect_captcha_ancestor(dom, node, None).is_some(),
                })
            }
            AiLocator::Aria { role, name, name_contains, nth } => {
                let Some(node) = self.a11y_find_aria(*role, name.as_deref(), name_contains.as_deref(), *nth, measurer) else {
                    return Err(AiActionError::ElementNotFound { detail: format!("ARIA locator (role={role:?}, name={name:?}) matched nothing") });
                };
                let Some(dom_node) = NonZeroU32::new((node.stable_key & 0xffff_ffff) as u32).map(NodeId) else {
                    return Err(AiActionError::ElementNotFound { detail: "invalid DOM node id".into() });
                };
                let frame_doc = self.host.owner_document(dom_node);
                Ok(ResolvedTarget {
                    ref_id: node.ref_id, frame_doc, iframe_el: self.host.frames.frame_of_doc(frame_doc),
                    dom_node, role: node.role, is_captcha: node.is_captcha,
                })
            }
        }
    }

    fn security_gate(&self, target: &ResolvedTarget, require_enabled: bool) -> Result<(), AiActionError> {
        let dom = &self.host.page.dom;
        if target.is_captcha {
            return Err(captcha_err(detect_captcha_ancestor(dom, target.dom_node, target.iframe_el).unwrap_or("captcha")));
        }
        if let Some(kind) = detect_captcha_ancestor(dom, target.dom_node, target.iframe_el) {
            return Err(captcha_err(kind));
        }
        if let Some(prompt) = match_pending_permission_ui(dom, target.dom_node, &self.a11y.pending_permissions) {
            return Err(AiActionError::PermissionRequiresHuman { kind: prompt.kind.clone(), origin: prompt.origin.clone() });
        }
        if require_enabled {
            let aria_dis = dom.get_attr(target.dom_node, "aria-disabled").is_some_and(|v| v.trim().eq_ignore_ascii_case("true"));
            if is_disabled(dom, target.dom_node) || aria_dis {
                return Err(AiActionError::ElementDisabled { detail: format!("target {} is disabled", target_label(target.ref_id, target.role)) });
            }
        }
        Ok(())
    }

    fn ensure_hit_point(&mut self, target: &ResolvedTarget, check_occlusion: bool, measurer: &mut dyn TextMeasurer) -> Result<Point, AiActionError> {
        self.host.flush_layout(measurer);
        let scroll_node = target.iframe_el.unwrap_or(target.dom_node);
        let compute_clipped = |sess: &mut PageSession, measurer: &mut dyn TextMeasurer| -> (Rect, Rect) {
            if let Some(ifr) = target.iframe_el {
                let (ib, ic) = node_bounds_and_clip(&sess.host.paint_tree, &sess.host.page.dom, ifr, sess.host.viewport, Point::ZERO, None);
                if ic.width < 1.0 || ic.height < 1.0 { return (ib, Rect::ZERO); }
                let fl = layout_iframe_doc(&sess.host, ifr, target.frame_doc, ib, ic, measurer);
                node_bounds_and_clip(&fl.paint_tree, &sess.host.page.dom, target.dom_node, sess.host.viewport, fl.origin, Some(fl.clip))
            } else {
                node_bounds_and_clip(&sess.host.paint_tree, &sess.host.page.dom, target.dom_node, sess.host.viewport, Point::ZERO, None)
            }
        };

        let (mut bounds, mut clipped) = compute_clipped(self, measurer);
        if clipped.width < 1.0 || clipped.height < 1.0 {
            scroll_node_into_view(&mut self.host, scroll_node, ScrollAlign::Center, ScrollAlign::Center, false, Some(false), false);
            self.host.flush_layout(measurer);
            (bounds, clipped) = compute_clipped(self, measurer);
        }
        if clipped.width < 1.0 || clipped.height < 1.0 {
            let reason = if bounds.width <= 0.0 || bounds.height <= 0.0 { "target has zero layout dimensions" } else { "target remains outside viewport after scrolling" };
            return Err(AiActionError::ElementOccluded { detail: reason.into(), occluder_tag: None });
        }
        if !check_occlusion {
            return Ok(Point::new(clipped.x + clipped.width * 0.5, clipped.y + clipped.height * 0.5));
        }

        let fl = target.iframe_el.map(|ifr| {
            let (ib, ic) = node_bounds_and_clip(&self.host.paint_tree, &self.host.page.dom, ifr, self.host.viewport, Point::ZERO, None);
            layout_iframe_doc(&self.host, ifr, target.frame_doc, ib, ic, measurer)
        });
        let _ = self.host.paint_cache.index_for(&self.host.paint_tree);
        let paint_index = self.host.paint_cache.take_index().expect("paint index built");
        let probed = probe_hit_point(&self.host, &paint_index, target.frame_doc, target.iframe_el, fl.as_ref(), target.dom_node, clipped);
        self.host.paint_cache.restore_index(paint_index);
        probed
            .map_err(|occluder_tag| AiActionError::ElementOccluded {
                detail: format!("target {} is covered by another element", target_label(target.ref_id, target.role)),
                occluder_tag,
            })
    }

    /// With a `grant`, only on the element it was given for.
    fn execute_one_action(
        &mut self, action: &AiBrowserAction, grant: Option<&AiActionGrant>, measurer: &mut dyn TextMeasurer, events: &mut Events,
    ) -> Result<AiActionResult, AiActionError> {
        let (doc_before, gen_before) = (self.document, self.host.page.dom.generation());
        self.host.clock.refresh_anim();

        let target = match action.locator() {
            Some(locator) => Some(self.resolve_locator(locator, measurer)?),
            None => self.aim_at_focus(action, self.host.input.focus)?,
        };
        if let Some(grant) = grant { self.check_target(grant, target.as_ref())?; }
        if let Some(t) = &target { self.security_gate(t, needs_enabled(action))?; }
        let target_ref = target.as_ref().and_then(|t| t.ref_id);
        let label = target.as_ref().map_or_else(String::new, |t| target_label(t.ref_id, t.role));

        let (action_name, summary) = match (action, &target) {
            (AiBrowserAction::Click { button, .. }, Some(t)) => {
                let pt = self.ensure_hit_point(t, true, measurer)?;
                self.dispatch_click_target(Order { action, grant, target: t }, t, pt, *button, false, measurer, events)?;
                ("click", format!("clicked {label}"))
            }
            (AiBrowserAction::DoubleClick { .. }, Some(t)) => {
                let pt = self.ensure_hit_point(t, true, measurer)?;
                self.dispatch_click_target(Order { action, grant, target: t }, t, pt, 0, true, measurer, events)?;
                ("double_click", format!("double-clicked {label}"))
            }
            (AiBrowserAction::Hover { .. }, Some(t)) => {
                let pt = self.ensure_hit_point(t, false, measurer)?;
                self.handle_input(WebInputEvent::MouseMove { x: pt.x, y: pt.y }, events);
                ("hover", format!("hovered {label}"))
            }
            (AiBrowserAction::Focus { .. }, Some(t)) => {
                let _ = self.ensure_hit_point(t, false, measurer);
                self.set_focus(Some(t.dom_node), events);
                ("focus", format!("focused {label}"))
            }
            (AiBrowserAction::ClearAndFill { text, submit, .. }, Some(t)) => {
                ("clear_and_fill", self.exec_clear_and_fill(Order { action, grant, target: t }, text, *submit, measurer, events)?)
            }
            (AiBrowserAction::TypeText { text, submit, .. }, Some(t)) => {
                let order = Order { action, grant, target: t };
                let is_pw = self.focus_for_input(order, measurer, events)?;
                self.verify_text_editable(t.dom_node)?;
                self.handle_input(WebInputEvent::TextInput { text: text.clone() }, events);
                if *submit && self.document == doc_before { self.dispatch_enter(order, measurer, events)?; }
                ("type_text", if is_pw {
                    format!("typed into password field {label} (redacted)")
                } else {
                    format!("typed {} chars into {label}", text.chars().count())
                })
            }
            (AiBrowserAction::PressKey { key, code, shift, ctrl, alt, meta, .. }, t) => {
                let is_pw = match t {
                    Some(target) => self.focus_for_input(Order { action, grant, target }, measurer, events)?,
                    None => false,
                };
                let code_str = code.clone().unwrap_or_else(|| default_key_code(key));
                self.handle_input(WebInputEvent::KeyDown { key: key.clone(), code: code_str.clone(), shift: *shift, ctrl: *ctrl, alt: *alt, meta: *meta }, events);
                if self.document == doc_before {
                    self.handle_input(WebInputEvent::KeyUp { key: key.clone(), code: code_str, shift: *shift, ctrl: *ctrl, alt: *alt, meta: *meta }, events);
                }
                ("press_key", if is_pw { "pressed key in password field (redacted)".into() } else { format!("pressed key '{}'", sanitize_untrusted(key, 32)) })
            }
            (AiBrowserAction::SelectOption { value, label, index, .. }, Some(t)) => {
                ("select_option", self.exec_select_option(Order { action, grant, target: t }, value.as_deref(), label.as_deref(), *index, measurer, events)?)
            }
            (AiBrowserAction::SetChecked { checked, .. }, Some(t)) => ("set_checked", self.exec_set_checked(Order { action, grant, target: t }, *checked, measurer, events)?),
            (AiBrowserAction::SetRangeValue { value, .. }, Some(t)) => {
                if !value.is_finite() { return Err(AiActionError::InvalidArgument { detail: "range value must be finite".into() }); }
                ("set_range", self.exec_set_range(t, *value, events)?)
            }
            (AiBrowserAction::ScrollIntoView { align, .. }, Some(t)) => {
                let a = map_scroll_align(*align);
                scroll_node_into_view(&mut self.host, t.iframe_el.unwrap_or(t.dom_node), a, a, false, Some(false), false);
                self.host.flush_layout(measurer);
                ("scroll_into_view", format!("scrolled {label} into view"))
            }
            (AiBrowserAction::ScrollBy { dx, dy, .. }, t) => {
                if let Some(t) = t {
                    self.scroll_node_by(t.iframe_el.unwrap_or(t.dom_node), *dx, *dy);
                } else {
                    let cur = self.host.paint_tree.viewport_scroll;
                    self.scroll_viewport(Point::new(cur.x + *dx, cur.y + *dy));
                }
                ("scroll_by", format!("scrolled by ({dx:.0}, {dy:.0})"))
            }
            (_, None) => return Err(AiActionError::ElementNotFound { detail: "no element to act on".into() }),
        };

        self.settle(measurer, events);
        Ok(AiActionResult {
            action: action_name,
            target_ref,
            navigated: self.document != doc_before || self.pending.is_some(),
            dom_generation_before: gen_before,
            dom_generation_after: self.host.page.dom.generation(),
            summary,
        })
    }

    /// What an action without a target reaches while `focus` has the focus.
    fn aim_at_focus(&self, action: &AiBrowserAction, focus: Option<NodeId>) -> Result<Option<ResolvedTarget>, AiActionError> {
        if matches!(action, AiBrowserAction::ScrollBy { .. }) { return Ok(None); }
        let Some(focus) = focus else {
            if matches!(action, AiBrowserAction::PressKey { .. }) { return Ok(None); }
            return Err(AiActionError::ElementNotFound { detail: "no focused element for type_text".into() });
        };
        let frame_doc = self.host.owner_document(focus);
        Ok(Some(ResolvedTarget {
            ref_id: self.host.lookup_ref(focus),
            frame_doc, iframe_el: self.host.frames.frame_of_doc(frame_doc), dom_node: focus,
            role: compute_role(&self.host, frame_doc, focus),
            is_captcha: detect_captcha_ancestor(&self.host.page.dom, focus, None).is_some(),
        }))
    }

    fn focus_for_input(&mut self, order: Order<'_>, measurer: &mut dyn TextMeasurer, events: &mut Events) -> Result<bool, AiActionError> {
        let t = order.target;
        let protected = |s: &Self| s.host.page.dom.element_data(t.dom_node).is_some_and(|d| is_protected_field(d, t.role));
        let was_protected = protected(self);
        if self.host.input.focus == Some(t.dom_node) { return Ok(was_protected); }
        let doc = self.document;
        let _ = self.ensure_hit_point(t, false, measurer);
        self.set_focus(Some(t.dom_node), events);
        // Focus handlers can change the input type or redirect subsequent keystrokes.
        self.recheck(order, t.dom_node, measurer)?;
        if self.document != doc || self.host.input.focus != Some(t.dom_node)
            || !self.host.page.dom.is_connected(t.frame_doc, t.dom_node)
        {
            return Err(AiActionError::ElementNotFound { detail: "input target changed during focus".into() });
        }
        self.security_gate(t, true)?;
        Ok(was_protected || protected(self))
    }

    /// Fails when the page has put something else under the pointer since `pt` was found.
    fn check_still_under(&mut self, target: &ResolvedTarget, pt: Point, measurer: &mut dyn TextMeasurer) -> Result<(), AiActionError> {
        self.flush_layout_if_dirty(measurer);
        let _ = self.host.paint_cache.index_for(&self.host.paint_tree);
        let paint_index = self.host.paint_cache.take_index().expect("paint index built");
        let hit = is_hit_at(&self.host, &paint_index, target.frame_doc, target.dom_node, pt);
        self.host.paint_cache.restore_index(paint_index);
        if hit { return Ok(()); }
        Err(AiActionError::ElementOccluded {
            detail: format!("target {} moved from under the pointer", target_label(target.ref_id, target.role)), occluder_tag: None,
        })
    }

    /// Clicks `at`, the target of `order` or the option picked in it.
    #[allow(clippy::too_many_arguments)]
    fn dispatch_click_target(&mut self, order: Order<'_>, at: &ResolvedTarget, pt: Point, button: u8, double: bool, measurer: &mut dyn TextMeasurer,
        events: &mut Events) -> Result<(), AiActionError> {
        let (doc, n) = (self.document, at.dom_node);
        // A click that was allowed may take the page away; what would come after it does not.
        let left = |s: &Self| s.document != doc || s.pending.is_some();
        if at.iframe_el.is_some() {
            let nums = [("clientX", pt.x as f64), ("clientY", pt.y as f64), ("button", f64::from(button))];
            let mk_init = || EventInit { numbers: &nums, ..Default::default() };
            for (kind, cls) in [("pointerdown", "PointerEvent"), ("mousedown", "MouseEvent"), ("pointerup", "PointerEvent"), ("mouseup", "MouseEvent")] {
                self.fire(Some(n), kind, cls, true, true, mk_init(), events);
                self.recheck(order, n, measurer)?;
                if self.document != doc { return Ok(()); }
            }
            let allowed = self.fire(Some(n), "click", "MouseEvent", true, true, mk_init(), events);
            if allowed && button == 0 && self.document == doc {
                self.recheck(order, n, measurer)?;
                self.activate(n, events);
            }
            if double && !left(self) {
                self.recheck(order, n, measurer)?;
                self.fire(Some(n), "dblclick", "MouseEvent", true, true, mk_init(), events);
            }
            return Ok(());
        }
        self.handle_input(WebInputEvent::MouseMove { x: pt.x, y: pt.y }, events);
        for clicks in 1..=if double { 2 } else { 1 } {
            self.recheck(order, n, measurer)?;
            if self.document != doc { return Ok(()); }
            self.check_still_under(at, pt, measurer)?;
            self.handle_input(WebInputEvent::MouseDown { x: pt.x, y: pt.y, button, clicks }, events);
            let held = self.recheck(order, n, measurer)
                .and_then(|()| if order.grant.is_some() { self.check_still_under(at, pt, measurer) } else { Ok(()) });
            if self.document != doc { return held; }
            if held.is_err() {
                // Lets go of the button where that is no click, also for a page that holds on to the pointer.
                self.host.input.capture = None;
                self.handle_input(WebInputEvent::MouseUp { x: pt.x, y: OFF_PAGE, button }, events);
                return held;
            }
            self.handle_input(WebInputEvent::MouseUp { x: pt.x, y: pt.y, button }, events);
            if left(self) { return Ok(()); }
        }
        if double {
            self.recheck(order, n, measurer)?;
            self.mouse(n, "dblclick", true, true, 0, events);
        }
        Ok(())
    }

    fn verify_text_editable(&self, node: NodeId) -> Result<bool, AiActionError> {
        let Some(data) = self.host.page.dom.element_data(node) else {
            return Err(AiActionError::ElementNotEditable { detail: "node is not an element".into() });
        };
        if is_text_control(data) {
            if data.attr("readonly").is_some() { return Err(AiActionError::ElementNotEditable { detail: "input is readonly".into() }); }
            return Ok(false);
        }
        if is_contenteditable(data) { return Ok(true); }
        Err(AiActionError::ElementNotEditable { detail: format!("<{}> is not an editable text control", data.tag) })
    }

    fn exec_clear_and_fill(&mut self, order: Order<'_>, text: &str, submit: bool, measurer: &mut dyn TextMeasurer, events: &mut Events) -> Result<String, AiActionError> {
        let (doc_before, target) = (self.document, order.target);
        self.verify_text_editable(target.dom_node)?;
        let is_pw = self.focus_for_input(order, measurer, events)?;
        let is_ce = self.verify_text_editable(target.dom_node)?;
        let (multiline, max_len) = {
            let data = self.host.page.dom.element_data(target.dom_node).unwrap();
            (is_ce || data.is_html("textarea"), data.attr("maxlength").and_then(|m| m.trim().parse::<usize>().ok()).unwrap_or(usize::MAX))
        };
        let sanitized: String = text.chars().filter(|&c| !c.is_control() || (multiline && c == '\n')).take(max_len).collect();
        let input_init = EventInit { strings: &[("data", &sanitized), ("inputType", "insertReplacementText")], ..Default::default() };
        if is_ce {
            while let Some(c) = self.host.page.dom.first_child(target.dom_node) { let _ = self.host.page.dom.remove_child(target.dom_node, c); }
            let tn = self.host.page.dom.create_text(&sanitized);
            let _ = self.host.page.dom.append_child(target.dom_node, tn);
            self.host.dirty.style = true;
            self.fire(Some(target.dom_node), "input", "InputEvent", true, false, input_init, events);
        } else {
            crate::value_range::assigned(&mut self.host, target.dom_node, &sanitized);
            self.set_value(target.dom_node, sanitized.clone());
            self.host.input.caret = sanitized.chars().count();
            self.fire(Some(target.dom_node), "input", "InputEvent", true, false, input_init, events);
            if self.document == doc_before {
                self.fire(Some(target.dom_node), "change", "Event", true, false, Default::default(), events);
            }
        }
        if submit && self.document == doc_before { self.dispatch_enter(order, measurer, events)?; }
        if is_pw {
            Ok(format!("filled password field {} (redacted)", target_label(target.ref_id, target.role)))
        } else {
            Ok(format!("filled {} with '{}'", target_label(target.ref_id, target.role), sanitize_untrusted(&sanitized, 64)))
        }
    }

    /// Presses Enter in the target of `order`, which the focus is still in.
    fn dispatch_enter(&mut self, order: Order<'_>, measurer: &mut dyn TextMeasurer, events: &mut Events) -> Result<(), AiActionError> {
        let doc = self.document;
        self.recheck(order, order.target.dom_node, measurer)?;
        if order.grant.is_some() && self.host.input.focus != Some(order.target.dom_node) { return Err(not_authorized("the focus has moved")); }
        self.handle_input(WebInputEvent::KeyDown { key: "Enter".into(), code: "Enter".into(), shift: false, ctrl: false, alt: false, meta: false }, events);
        if self.document == doc {
            self.handle_input(WebInputEvent::KeyUp { key: "Enter".into(), code: "Enter".into(), shift: false, ctrl: false, alt: false, meta: false }, events);
        }
        Ok(())
    }

    /// The option of `<select>` `node` that is meant.
    fn picked_option(&self, node: NodeId, value: Option<&str>, label: Option<&str>, index: Option<usize>) -> Option<SelectOption> {
        let dom = &self.host.page.dom;
        let mut opts = if dom.element_data(node)?.is_html("select") { options(dom, node) } else { return None };
        let at = if let Some(val) = value { opts.iter().position(|o| o.value == val) }
            else if let Some(lbl) = label { opts.iter().position(|o| o.label == lbl).or_else(|| opts.iter().position(|o| o.label.eq_ignore_ascii_case(lbl.trim()))) }
            else { index.filter(|&i| i < opts.len()) };
        at.map(|i| opts.swap_remove(i))
    }

    /// The option of ARIA list `target` that is meant.
    fn picked_aria_option(&self, target: &ResolvedTarget, value: Option<&str>, label: Option<&str>, index: Option<usize>) -> Option<NodeId> {
        let dom = &self.host.page.dom;
        let mut options = dom.descendants(target.dom_node).filter(|&n| compute_role(&self.host, target.frame_doc, n) == WebA11yRole::Option);
        if let Some(i) = index { return options.nth(i); }
        if let Some(v) = value { return options.find(|&n| dom.get_attr(n, "data-value") == Some(v) || dom.get_attr(n, "value") == Some(v)); }
        let label = label?.trim();
        options.find(|&n| dom.text_content(n).trim().eq_ignore_ascii_case(label))
    }

    fn exec_select_option(&mut self, order: Order<'_>, value: Option<&str>, label: Option<&str>, index: Option<usize>, measurer: &mut dyn TextMeasurer, events: &mut Events) -> Result<String, AiActionError> {
        let target = order.target;
        if value.is_none() && label.is_none() && index.is_none() {
            return Err(AiActionError::InvalidArgument { detail: "select_option requires value, label, or index".into() });
        }
        if self.host.page.dom.element_data(target.dom_node).is_some_and(|e| e.is_html("select")) {
            let Some(opt) = self.picked_option(target.dom_node, value, label, index) else {
                return Err(AiActionError::ElementNotFound { detail: format!("no matching <option> in {}", target_label(target.ref_id, target.role)) });
            };
            if is_disabled(&self.host.page.dom, opt.node) {
                return Err(AiActionError::ElementDisabled { detail: format!("option '{}' is disabled", sanitize_untrusted(&opt.label, 64)) });
            }
            let (chosen_val, chosen_lbl) = (opt.value.clone(), opt.label.clone());
            if let Some(form) = self.host.page.dom.form_state_mut(target.dom_node) {
                form.value = Some(chosen_val);
                self.host.dirty.style = true;
            }
            self.control_changed(target.dom_node, events);
            return Ok(format!("selected '{}' in {}", sanitize_untrusted(&chosen_lbl, 64), target_label(target.ref_id, target.role)));
        }
        if matches!(target.role, WebA11yRole::ListBox | WebA11yRole::ComboBox) {
            let Some(opt_node) = self.picked_aria_option(target, value, label, index) else { return Err(AiActionError::ElementNotFound { detail: "no matching ARIA option".into() }); };
            let ot = ResolvedTarget { ref_id: self.host.lookup_ref(opt_node), frame_doc: target.frame_doc, iframe_el: target.iframe_el, dom_node: opt_node, role: WebA11yRole::Option, is_captcha: target.is_captcha };
            let pt = self.ensure_hit_point(&ot, true, measurer)?;
            self.dispatch_click_target(order, &ot, pt, 0, false, measurer, events)?;
            return Ok(format!("selected ARIA option in {}", target_label(target.ref_id, target.role)));
        }
        Err(AiActionError::InvalidArgument { detail: format!("target {} is not a select/listbox", target_label(target.ref_id, target.role)) })
    }

    fn exec_set_checked(&mut self, order: Order<'_>, checked: bool, measurer: &mut dyn TextMeasurer, events: &mut Events) -> Result<String, AiActionError> {
        let target = order.target;
        let kind = self.host.page.dom.element_data(target.dom_node).filter(|e| e.is_html("input")).map(input_type);
        match kind.as_deref() {
            Some("checkbox") => {
                if self.host.page.dom.element_data(target.dom_node).is_some_and(is_checked) != checked {
                    set_checked(&mut self.host, target.dom_node, Some(checked));
                    self.control_changed(target.dom_node, events);
                }
                Ok(format!("set {} checked={checked}", target_label(target.ref_id, target.role)))
            }
            Some("radio") => {
                if !checked { return Err(AiActionError::InvalidArgument { detail: "cannot directly uncheck a radio button; select another option in its group".into() }); }
                if !self.host.page.dom.element_data(target.dom_node).is_some_and(is_checked) {
                    pick_radio(&mut self.host, target.dom_node);
                    self.control_changed(target.dom_node, events);
                }
                Ok(format!("selected radio {}", target_label(target.ref_id, target.role)))
            }
            _ if matches!(target.role, WebA11yRole::CheckBox | WebA11yRole::Switch | WebA11yRole::MenuItemCheckBox) => {
                let cur = if self.host.page.dom.get_attr(target.dom_node, "aria-checked").is_some_and(|v| v.trim().eq_ignore_ascii_case("true")) { WebA11yToggle::On } else { WebA11yToggle::Off };
                if (cur == WebA11yToggle::On) != checked {
                    let pt = self.ensure_hit_point(target, true, measurer)?;
                    self.dispatch_click_target(order, target, pt, 0, false, measurer, events)?;
                }
                Ok(format!("set {} checked={checked}", target_label(target.ref_id, target.role)))
            }
            _ => Err(AiActionError::InvalidArgument { detail: format!("target {} is not checkable", target_label(target.ref_id, target.role)) }),
        }
    }

    fn exec_set_range(&mut self, target: &ResolvedTarget, value: f64, events: &mut Events) -> Result<String, AiActionError> {
        let Some(data) = self.host.page.dom.element_data(target.dom_node) else {
            return Err(AiActionError::ElementNotFound { detail: "missing range node".into() });
        };
        if is_range(data) {
            let snapped = range_params(data).snap(value);
            self.set_value(target.dom_node, snapped.to_string());
            self.control_changed(target.dom_node, events);
            return Ok(format!("set {} range value={snapped}", target_label(target.ref_id, target.role)));
        }
        if data.is_html("input") && input_type(data) == "number" {
            self.set_value(target.dom_node, value.to_string());
            self.control_changed(target.dom_node, events);
            return Ok(format!("set {} value={value}", target_label(target.ref_id, target.role)));
        }
        if matches!(target.role, WebA11yRole::Slider | WebA11yRole::SpinButton) {
            let _ = self.host.page.dom.set_attr(target.dom_node, "aria-valuenow", &value.to_string());
            self.control_changed(target.dom_node, events);
            return Ok(format!("set {} aria-valuenow={value}", target_label(target.ref_id, target.role)));
        }
        Err(AiActionError::InvalidArgument { detail: format!("target {} is not a range/slider", target_label(target.ref_id, target.role)) })
    }

    fn scroll_node_by(&mut self, node: NodeId, dx: f32, dy: f32) {
        let mut at = self.host.paint_tree.index_of(layout_id(node));
        while let Some(idx) = at.filter(|&i| i != 0) {
            let pn = &self.host.paint_tree.nodes[idx];
            let (bs, max) = (&pn.style.box_style, pn.max_scroll());
            let sx = matches!(bs.overflow_x, Overflow::Auto | Overflow::Scroll) && max.x > 0.0;
            let sy = matches!(bs.overflow_y, Overflow::Auto | Overflow::Scroll) && max.y > 0.0;
            if let Some(id) = pn.id.filter(|_| sx || sy) {
                let to = Point::new(pn.scroll_offset.x + if sx { dx } else { 0.0 }, pn.scroll_offset.y + if sy { dy } else { 0.0 });
                self.restore = None;
                self.host.scroll_to(Some(id), to, false);
                return;
            }
            at = pn.parent;
        }
        let cur = self.host.paint_tree.viewport_scroll;
        self.scroll_viewport(Point::new(cur.x + dx, cur.y + dy));
    }
}
