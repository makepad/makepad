//! Semantic AI action locator resolution, stale-ref and security gates,
//! direct `PageSession` action dispatch, and single-turn batch executor.
#![forbid(unsafe_code)]

use crate::a11y::{
    detect_captcha_ancestor, match_pending_permission_ui, sanitize_untrusted, stable_key,
};
use crate::a11y_diff::compute_diff;
use crate::a11y_tree::{
    compute_role, is_contenteditable, layout_iframe_doc, node_bounds_and_clip, probe_hit_point,
};
use crate::cssom_runtime::{scroll_node_into_view, ScrollAlign};
use crate::dom_adapter::{is_checked, is_disabled};
use crate::events_js::EventInit;
use crate::form_build::{input_type, is_range, is_text_control, options, range_params};
use crate::interaction::{pick_radio, set_checked};
use crate::selector_query::parse_query_selector;
use crate::session::{Events, PageSession};
use crate::tree_build::layout_id;
use crate::RuntimeEvent;
use makepad_web_css::Overflow;
use makepad_web_dom::NodeId;
use makepad_web_types::{
    AiActionError, AiActionResult, AiBatchItemResult, AiBatchResult, AiBrowserAction,
    AiContentLimits, AiLocator, AiScrollAlign, Point, Rect, TextMeasurer, WebA11yFilter,
    WebA11yRef, WebA11yRole, WebA11yToggle, WebInputEvent,
};
use std::num::NonZeroU32;

pub(crate) struct ResolvedTarget {
    pub ref_id: Option<WebA11yRef>,
    pub frame_doc: NodeId,
    pub iframe_el: Option<NodeId>,
    pub dom_node: NodeId,
    pub role: WebA11yRole,
    pub is_captcha: bool,
}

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

impl PageSession {
    pub fn a11y_execute(
        &mut self, action: &AiBrowserAction, measurer: &mut dyn TextMeasurer,
    ) -> (Result<AiActionResult, AiActionError>, Vec<RuntimeEvent>) {
        let mut events = Vec::new();
        let res = self.execute_one_action(action, false, measurer, &mut events);
        (res, events)
    }

    pub fn a11y_execute_batch(
        &mut self, actions: &[AiBrowserAction], stop_on_error: bool, stop_on_navigation: bool,
        return_diff: bool, measurer: &mut dyn TextMeasurer,
    ) -> (AiBatchResult, Vec<RuntimeEvent>) {
        let base_snap = return_diff.then(|| self.a11y.history.back().map(|r| r.snapshot.clone())).flatten();
        let mut events = Vec::new();
        let mut results = Vec::with_capacity(actions.len());
        let (mut completed, mut stopped_early, mut navigated) = (0usize, false, false);

        for (index, action) in actions.iter().enumerate() {
            let outcome = self.execute_one_action(action, index > 0, measurer, &mut events);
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

    pub(crate) fn resolve_locator_target(
        &mut self, loc: &AiLocator, allow_same_batch_drift: bool, measurer: &mut dyn TextMeasurer,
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
                if !allow_same_batch_drift && snap_gen != cur_gen {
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
            AiLocator::Css { selector, nth } => {
                let query = parse_query_selector(selector).map_err(|()| AiActionError::InvalidLocator { detail: format!("invalid CSS selector: {selector}") })?;
                let (doc, dom) = (self.host.page.doc, &self.host.page.dom);
                let Some(node) = dom.descendants(doc)
                    .filter(|&n| dom.element_data(n).is_some() && query.matches_node(&self.host, None, doc, None, n))
                    .nth(*nth)
                else {
                    return Err(AiActionError::ElementNotFound { detail: format!("CSS selector '{selector}' (nth={nth}) matched nothing") });
                };
                Ok(ResolvedTarget {
                    ref_id: self.a11y.lookup_ref(stable_key(self.document, node)),
                    frame_doc: doc, iframe_el: None, dom_node: node,
                    role: compute_role(&self.host, doc, node),
                    is_captcha: detect_captcha_ancestor(dom, node, None).is_some(),
                })
            }
            AiLocator::Aria { role, name, name_contains, nth } => {
                let filter = WebA11yFilter {
                    limits: AiContentLimits { max_nodes: 2000, max_snapshot_bytes: 64 * 1024, ..Default::default() },
                    ..Default::default()
                };
                let rec = self.build_snapshot_record(&filter, false, measurer);
                let want_sub = name_contains.as_ref().map(|s| s.to_ascii_lowercase());
                let Some(node) = rec.snapshot.nodes.iter()
                    .filter(|n| role.is_none_or(|r| n.role == r))
                    .filter(|n| name.as_ref().is_none_or(|w| n.name.eq_ignore_ascii_case(w)))
                    .filter(|n| want_sub.as_ref().is_none_or(|sub| n.name.to_ascii_lowercase().contains(sub)))
                    .nth(*nth)
                else {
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
            scroll_node_into_view(&mut self.host, scroll_node, ScrollAlign::Center, ScrollAlign::Center, false, false, false);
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

    fn execute_one_action(
        &mut self, action: &AiBrowserAction, allow_drift: bool, measurer: &mut dyn TextMeasurer, events: &mut Events,
    ) -> Result<AiActionResult, AiActionError> {
        let (doc_before, gen_before) = (self.document, self.host.page.dom.generation());
        self.host.clock.refresh_anim();

        let (action_name, target_ref, summary) = match action {
            AiBrowserAction::Click { target, button } => {
                let t = self.resolve_locator_target(target, allow_drift, measurer)?;
                self.security_gate(&t, true)?;
                let pt = self.ensure_hit_point(&t, true, measurer)?;
                self.dispatch_click_target(&t, pt, *button, false, events);
                ("click", t.ref_id, format!("clicked {}", target_label(t.ref_id, t.role)))
            }
            AiBrowserAction::DoubleClick { target } => {
                let t = self.resolve_locator_target(target, allow_drift, measurer)?;
                self.security_gate(&t, true)?;
                let pt = self.ensure_hit_point(&t, true, measurer)?;
                self.dispatch_click_target(&t, pt, 0, true, events);
                ("double_click", t.ref_id, format!("double-clicked {}", target_label(t.ref_id, t.role)))
            }
            AiBrowserAction::Hover { target } => {
                let t = self.resolve_locator_target(target, allow_drift, measurer)?;
                self.security_gate(&t, false)?;
                let pt = self.ensure_hit_point(&t, false, measurer)?;
                self.handle_input(WebInputEvent::MouseMove { x: pt.x, y: pt.y }, events);
                ("hover", t.ref_id, format!("hovered {}", target_label(t.ref_id, t.role)))
            }
            AiBrowserAction::Focus { target } => {
                let t = self.resolve_locator_target(target, allow_drift, measurer)?;
                self.security_gate(&t, true)?;
                let _ = self.ensure_hit_point(&t, false, measurer);
                self.set_focus(Some(t.dom_node), events);
                ("focus", t.ref_id, format!("focused {}", target_label(t.ref_id, t.role)))
            }
            AiBrowserAction::ClearAndFill { target, text, submit } => {
                let t = self.resolve_locator_target(target, allow_drift, measurer)?;
                self.security_gate(&t, true)?;
                ("clear_and_fill", t.ref_id, self.exec_clear_and_fill(&t, text, *submit, measurer, events)?)
            }
            AiBrowserAction::TypeText { target, text, submit } => {
                let t = self.resolve_focus_or_target(target.as_ref(), allow_drift, measurer, events)?;
                self.verify_text_editable(t.dom_node)?;
                self.handle_input(WebInputEvent::TextInput { text: text.clone() }, events);
                if *submit && self.document == doc_before { self.dispatch_enter(events); }
                let s = if t.role == WebA11yRole::PasswordBox {
                    format!("typed into password field {} (redacted)", target_label(t.ref_id, t.role))
                } else {
                    format!("typed {} chars into {}", text.chars().count(), target_label(t.ref_id, t.role))
                };
                ("type_text", t.ref_id, s)
            }
            AiBrowserAction::PressKey { target, key, code, shift, ctrl, alt, meta } => {
                let t_ref = if let Some(loc) = target {
                    let t = self.resolve_locator_target(loc, allow_drift, measurer)?;
                    self.security_gate(&t, true)?;
                    self.set_focus(Some(t.dom_node), events);
                    t.ref_id
                } else if let Some(focus) = self.host.input.focus {
                    if let Some(kind) = detect_captcha_ancestor(&self.host.page.dom, focus, None) { return Err(captcha_err(kind)); }
                    self.a11y.lookup_ref(stable_key(self.document, focus))
                } else { None };
                let is_pw = self.host.input.focus.is_some_and(|n| compute_role(&self.host, self.host.page.doc, n) == WebA11yRole::PasswordBox);
                let code_str = code.clone().unwrap_or_else(|| default_key_code(key));
                self.handle_input(WebInputEvent::KeyDown { key: key.clone(), code: code_str.clone(), shift: *shift, ctrl: *ctrl, alt: *alt, meta: *meta }, events);
                if self.document == doc_before {
                    self.handle_input(WebInputEvent::KeyUp { key: key.clone(), code: code_str, shift: *shift, ctrl: *ctrl, alt: *alt, meta: *meta }, events);
                }
                let s = if is_pw { "pressed key in password field (redacted)".into() } else { format!("pressed key '{}'", sanitize_untrusted(key, 32)) };
                ("press_key", t_ref, s)
            }
            AiBrowserAction::SelectOption { target, value, label, index } => {
                let t = self.resolve_locator_target(target, allow_drift, measurer)?;
                self.security_gate(&t, true)?;
                ("select_option", t.ref_id, self.exec_select_option(&t, value.as_deref(), label.as_deref(), *index, measurer, events)?)
            }
            AiBrowserAction::SetChecked { target, checked } => {
                let t = self.resolve_locator_target(target, allow_drift, measurer)?;
                self.security_gate(&t, true)?;
                ("set_checked", t.ref_id, self.exec_set_checked(&t, *checked, measurer, events)?)
            }
            AiBrowserAction::SetRangeValue { target, value } => {
                if !value.is_finite() { return Err(AiActionError::InvalidArgument { detail: "range value must be finite".into() }); }
                let t = self.resolve_locator_target(target, allow_drift, measurer)?;
                self.security_gate(&t, true)?;
                ("set_range", t.ref_id, self.exec_set_range(&t, *value, events)?)
            }
            AiBrowserAction::ScrollIntoView { target, align } => {
                let t = self.resolve_locator_target(target, allow_drift, measurer)?;
                self.security_gate(&t, false)?;
                let a = map_scroll_align(*align);
                scroll_node_into_view(&mut self.host, t.iframe_el.unwrap_or(t.dom_node), a, a, false, false, false);
                self.host.flush_layout(measurer);
                ("scroll_into_view", t.ref_id, format!("scrolled {} into view", target_label(t.ref_id, t.role)))
            }
            AiBrowserAction::ScrollBy { target, dx, dy } => {
                let t_ref = if let Some(loc) = target {
                    let t = self.resolve_locator_target(loc, allow_drift, measurer)?;
                    self.security_gate(&t, false)?;
                    self.scroll_node_by(t.iframe_el.unwrap_or(t.dom_node), *dx, *dy);
                    t.ref_id
                } else {
                    let cur = self.host.paint_tree.viewport_scroll;
                    self.scroll_viewport(Point::new(cur.x + *dx, cur.y + *dy));
                    None
                };
                ("scroll_by", t_ref, format!("scrolled by ({dx:.0}, {dy:.0})"))
            }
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

    fn resolve_focus_or_target(&mut self, target: Option<&AiLocator>, allow_drift: bool, measurer: &mut dyn TextMeasurer, events: &mut Events) -> Result<ResolvedTarget, AiActionError> {
        if let Some(loc) = target {
            let t = self.resolve_locator_target(loc, allow_drift, measurer)?;
            self.security_gate(&t, true)?;
            let _ = self.ensure_hit_point(&t, false, measurer);
            self.set_focus(Some(t.dom_node), events);
            return Ok(t);
        }
        let Some(focus) = self.host.input.focus else {
            return Err(AiActionError::ElementNotFound { detail: "no focused element for type_text".into() });
        };
        let t = ResolvedTarget {
            ref_id: self.a11y.lookup_ref(stable_key(self.document, focus)),
            frame_doc: self.host.owner_document(focus), iframe_el: None, dom_node: focus,
            role: compute_role(&self.host, self.host.page.doc, focus),
            is_captcha: detect_captcha_ancestor(&self.host.page.dom, focus, None).is_some(),
        };
        self.security_gate(&t, true)?;
        Ok(t)
    }

    fn dispatch_click_target(&mut self, target: &ResolvedTarget, pt: Point, button: u8, double: bool, events: &mut Events) {
        let doc = self.document;
        if target.iframe_el.is_some() {
            let n = target.dom_node;
            let nums = [("clientX", pt.x as f64), ("clientY", pt.y as f64), ("button", f64::from(button))];
            let mk_init = || EventInit { numbers: &nums, ..Default::default() };
            for (kind, cls) in [("pointerdown", "PointerEvent"), ("mousedown", "MouseEvent"), ("pointerup", "PointerEvent"), ("mouseup", "MouseEvent")] {
                self.fire(Some(n), kind, cls, true, true, mk_init(), events);
                if self.document != doc { return; }
            }
            let allowed = self.fire(Some(n), "click", "MouseEvent", true, true, mk_init(), events);
            if allowed && button == 0 && self.document == doc { self.activate(n, events); }
            if double && self.document == doc { self.fire(Some(n), "dblclick", "MouseEvent", true, true, mk_init(), events); }
            return;
        }
        self.handle_input(WebInputEvent::MouseMove { x: pt.x, y: pt.y }, events);
        if self.document != doc { return; }
        self.handle_input(WebInputEvent::MouseDown { x: pt.x, y: pt.y, button, clicks: 1 }, events);
        if self.document != doc { return; }
        self.handle_input(WebInputEvent::MouseUp { x: pt.x, y: pt.y, button }, events);
        if double && self.document == doc {
            self.handle_input(WebInputEvent::MouseDown { x: pt.x, y: pt.y, button: 0, clicks: 2 }, events);
            if self.document != doc { return; }
            self.handle_input(WebInputEvent::MouseUp { x: pt.x, y: pt.y, button: 0 }, events);
            if self.document == doc { self.mouse(target.dom_node, "dblclick", true, true, 0, events); }
        }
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

    fn exec_clear_and_fill(&mut self, target: &ResolvedTarget, text: &str, submit: bool, measurer: &mut dyn TextMeasurer, events: &mut Events) -> Result<String, AiActionError> {
        let doc_before = self.document;
        let is_ce = self.verify_text_editable(target.dom_node)?;
        let _ = self.ensure_hit_point(target, false, measurer);
        self.set_focus(Some(target.dom_node), events);
        if self.document != doc_before { return Ok("navigation triggered during focus".into()); }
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
            self.set_value(target.dom_node, sanitized.clone());
            self.host.input.caret = sanitized.chars().count();
            self.fire(Some(target.dom_node), "input", "InputEvent", true, false, input_init, events);
            if self.document == doc_before {
                self.fire(Some(target.dom_node), "change", "Event", true, false, Default::default(), events);
            }
        }
        if submit && self.document == doc_before { self.dispatch_enter(events); }
        if target.role == WebA11yRole::PasswordBox {
            Ok(format!("filled password field {} (redacted)", target_label(target.ref_id, target.role)))
        } else {
            Ok(format!("filled {} with '{}'", target_label(target.ref_id, target.role), sanitize_untrusted(&sanitized, 64)))
        }
    }

    fn dispatch_enter(&mut self, events: &mut Events) {
        let doc = self.document;
        self.handle_input(WebInputEvent::KeyDown { key: "Enter".into(), code: "Enter".into(), shift: false, ctrl: false, alt: false, meta: false }, events);
        if self.document == doc {
            self.handle_input(WebInputEvent::KeyUp { key: "Enter".into(), code: "Enter".into(), shift: false, ctrl: false, alt: false, meta: false }, events);
        }
    }

    fn exec_select_option(&mut self, target: &ResolvedTarget, value: Option<&str>, label: Option<&str>, index: Option<usize>, measurer: &mut dyn TextMeasurer, events: &mut Events) -> Result<String, AiActionError> {
        if value.is_none() && label.is_none() && index.is_none() {
            return Err(AiActionError::InvalidArgument { detail: "select_option requires value, label, or index".into() });
        }
        if self.host.page.dom.element_data(target.dom_node).is_some_and(|e| e.is_html("select")) {
            let opts = options(&self.host.page.dom, target.dom_node);
            let picked = if let Some(val) = value { opts.iter().find(|o| o.value == val) }
                else if let Some(lbl) = label { opts.iter().find(|o| o.label == lbl).or_else(|| opts.iter().find(|o| o.label.eq_ignore_ascii_case(lbl.trim()))) }
                else { index.and_then(|i| opts.get(i)) };
            let Some(opt) = picked else {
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
            let dom = &self.host.page.dom;
            let opt_nodes: Vec<NodeId> = dom.descendants(target.dom_node)
                .filter(|&n| compute_role(&self.host, target.frame_doc, n) == WebA11yRole::Option).collect();
            let picked = if let Some(i) = index { opt_nodes.get(i).copied() }
                else if let Some(v) = value { opt_nodes.iter().copied().find(|&n| dom.get_attr(n, "data-value") == Some(v) || dom.get_attr(n, "value") == Some(v)) }
                else { label.and_then(|l| opt_nodes.iter().copied().find(|&n| dom.text_content(n).trim().eq_ignore_ascii_case(l.trim()))) };
            let Some(opt_node) = picked else { return Err(AiActionError::ElementNotFound { detail: "no matching ARIA option".into() }); };
            let ot = ResolvedTarget { ref_id: self.a11y.lookup_ref(stable_key(self.document, opt_node)), frame_doc: target.frame_doc, iframe_el: target.iframe_el, dom_node: opt_node, role: WebA11yRole::Option, is_captcha: target.is_captcha };
            let pt = self.ensure_hit_point(&ot, true, measurer)?;
            self.dispatch_click_target(&ot, pt, 0, false, events);
            return Ok(format!("selected ARIA option in {}", target_label(target.ref_id, target.role)));
        }
        Err(AiActionError::InvalidArgument { detail: format!("target {} is not a select/listbox", target_label(target.ref_id, target.role)) })
    }

    fn exec_set_checked(&mut self, target: &ResolvedTarget, checked: bool, measurer: &mut dyn TextMeasurer, events: &mut Events) -> Result<String, AiActionError> {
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
                    self.dispatch_click_target(target, pt, 0, false, events);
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
