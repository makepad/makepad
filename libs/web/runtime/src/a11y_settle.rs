//! Deterministic settle status, blocker enumeration, `wait_for` condition
//! evaluation, and event-driven blocking settle helper for headless tests.
#![forbid(unsafe_code)]

use crate::a11y_tree::node_bounds_and_clip;
use crate::scripts::ReadyState;
use crate::selector_query::parse_query_selector;
use crate::session::PageSession;
use crate::RuntimeEvent;
use makepad_web_css::{Display, Visibility};
use makepad_web_types::{
    AiSettleOptions, AiSettleReport, AiSettleStatus, AiWaitCondition, Point,
    TextMeasurer,
};
use std::time::{Duration, Instant};

impl PageSession {
    /// Returns a snapshot of every signal that determines whether the page is
    /// settled (network, parser, layout, observers, smooth scrolls, rAF/animations).
    pub fn a11y_settle_status(&self) -> AiSettleStatus {
        let dirty = &self.host.dirty;
        AiSettleStatus {
            loading: self.loading || self.pending.is_some(),
            ready_state_complete: self.host.ready_state == ReadyState::Complete,
            inflight_subresources: self.outstanding,
            inflight_fetches: self.host.pending_fetches.len(),
            inflight_xhrs: self.host.xhrs.inflight_count(),
            pending_raf: !self.host.raf_queue.is_empty() || self.has_active_animations(),
            smooth_scroll_active: self.host.smooth_scrolls.is_active(),
            dirty_pipeline: dirty.engine
                || dirty.hints
                || dirty.style
                || dirty.layout_pending()
                || dirty.paint
                || dirty.has_layout_approx(),
            pending_observers: self.host.intersection_pending
                || self.host.resize_pending
                || !self.host.pending_reads.is_empty(),
            dom_generation: self.host.page.dom.generation(),
        }
    }

    /// Evaluates whether `cond` currently holds on the page.
    pub fn a11y_check_condition(
        &mut self,
        cond: &AiWaitCondition,
        opts: &AiSettleOptions,
        measurer: &mut dyn TextMeasurer,
    ) -> bool {
        match cond {
            AiWaitCondition::Settled => {
                self.a11y_settle_status().is_quiet(opts.ignore_continuous_anims)
            }
            AiWaitCondition::LoadComplete => {
                !self.loading
                    && self.pending.is_none()
                    && self.host.ready_state == ReadyState::Complete
            }
            AiWaitCondition::SelectorVisible { selector } => {
                self.selector_has_visible_match(selector, measurer)
            }
            AiWaitCondition::SelectorHidden { selector } => {
                !self.selector_has_visible_match(selector, measurer)
            }
            AiWaitCondition::RoleName { role, name_contains } => {
                self.a11y_find_aria(*role, None, Some(name_contains), 0, measurer).is_some()
            }
            AiWaitCondition::TextPresent { text } => {
                let needle = text.to_ascii_lowercase();
                self.a11y_query_nodes(measurer).iter().any(|n| {
                    n.name.to_ascii_lowercase().contains(&needle)
                        || n.value.to_ascii_lowercase().contains(&needle)
                        || n.description.to_ascii_lowercase().contains(&needle)
                })
            }
            AiWaitCondition::UrlContains { substring } => self.url.contains(substring.as_str()),
        }
    }

    /// Event-driven blocking settle helper (for headless tests and synchronous callers).
    /// Blocks on `self.worker.recv_timeout(...)` with zero busy-spin or `sleep()`.
    pub fn a11y_wait_blocking(
        &mut self,
        cond: &AiWaitCondition,
        opts: AiSettleOptions,
        measurer: &mut dyn TextMeasurer,
    ) -> (AiSettleReport, Vec<RuntimeEvent>) {
        let opts = opts.clamped();
        let start = Instant::now();
        let deadline = start + Duration::from_millis(opts.timeout_ms);
        let quiet_dur = Duration::from_millis(opts.quiet_ms);
        let mut events = Vec::new();
        let mut raf_ticks = 0u32;
        let mut quiet_since: Option<Instant> = None;
        let mut last_gen = self.host.page.dom.generation();

        loop {
            events.extend(self.poll(measurer));
            if (!self.host.raf_queue.is_empty() || self.host.smooth_scrolls.is_active())
                && raf_ticks < opts.max_raf_ticks
            {
                events.extend(self.tick(true, measurer));
                raf_ticks += 1;
            }

            let cur_gen = self.host.page.dom.generation();
            if cur_gen != last_gen {
                last_gen = cur_gen;
                quiet_since = None;
            }

            let status = self.a11y_settle_status();
            let settled = status.is_quiet(opts.ignore_continuous_anims);
            let matches_now = match cond {
                AiWaitCondition::Settled => settled,
                _ => self.a11y_check_condition(cond, &opts, measurer),
            };
            let quiet_left = if matches_now {
                let since = quiet_since.get_or_insert_with(Instant::now);
                Some(quiet_dur.saturating_sub(since.elapsed()))
            } else {
                quiet_since = None;
                None
            };
            let matched = quiet_left == Some(Duration::ZERO);
            let left = deadline.saturating_duration_since(Instant::now());
            if matched || left.is_zero() {
                let blockers = if matched { Vec::new() } else { self.describe_settle_blockers(cond, &opts, status) };
                let report = AiSettleReport {
                    settled,
                    matched,
                    elapsed_ms: start.elapsed().as_millis() as u64,
                    status,
                    blockers,
                };
                return (report, events);
            }

            let wait = self.next_wakeup().unwrap_or(left).min(quiet_left.unwrap_or(left)).min(left);
            if wait.is_zero() { continue; }
            if let Some(done) = self.worker.recv_timeout(wait) {
                quiet_since = None;
                raf_ticks = 0;
                events.extend(self.turn(Some(done), false, measurer));
            }
        }
    }

    pub(crate) fn describe_settle_blockers(
        &self,
        cond: &AiWaitCondition,
        opts: &AiSettleOptions,
        status: AiSettleStatus,
    ) -> Vec<String> {
        let mut out = Vec::new();
        if status.loading {
            out.push("document loading".to_string());
        }
        if !status.ready_state_complete {
            out.push(format!("readyState is '{}'", self.host.ready_state.as_str()));
        }
        if status.inflight_subresources > 0 {
            out.push(format!("{} inflight subresources", status.inflight_subresources));
        }
        if status.inflight_fetches > 0 {
            out.push(format!("{} inflight fetch() requests", status.inflight_fetches));
        }
        if status.inflight_xhrs > 0 {
            out.push(format!("{} inflight XHR requests", status.inflight_xhrs));
        }
        if status.smooth_scroll_active {
            out.push("smooth scroll active".to_string());
        }
        if status.dirty_pipeline {
            out.push("dirty style/layout/paint pipeline".to_string());
        }
        if status.pending_observers {
            out.push("pending intersection/resize observers".to_string());
        }
        if !opts.ignore_continuous_anims && status.pending_raf {
            out.push("active animations or pending requestAnimationFrame".to_string());
        }
        match cond {
            AiWaitCondition::Settled | AiWaitCondition::LoadComplete => {}
            AiWaitCondition::SelectorVisible { selector } => {
                out.push(format!("selector '{selector}' not visible"));
            }
            AiWaitCondition::SelectorHidden { selector } => {
                out.push(format!("selector '{selector}' still visible"));
            }
            AiWaitCondition::RoleName { role, name_contains } => {
                out.push(format!("no node matching role={role:?} name~='{name_contains}'"));
            }
            AiWaitCondition::TextPresent { text } => {
                out.push(format!("text '{text}' not present"));
            }
            AiWaitCondition::UrlContains { substring } => {
                out.push(format!("url does not contain '{substring}'"));
            }
        }
        if out.is_empty() {
            out.push("quiet window did not complete before timeout".to_string());
        }
        out
    }

    fn selector_has_visible_match(
        &mut self,
        selector: &str,
        measurer: &mut dyn TextMeasurer,
    ) -> bool {
        let Ok(query) = parse_query_selector(selector) else {
            return false;
        };
        if self.host.dirty.style
            || self.host.dirty.layout_pending()
            || self.host.dirty.engine
            || self.host.dirty.hints
            || self.host.page.generation != Some(self.host.page.dom.generation())
        {
            self.host.flush_layout(measurer);
        }
        let doc = self.host.page.doc;
        let dom = &self.host.page.dom;
        let matches = query.matcher(&self.host, None, doc, None);
        for n in dom.descendants(doc).filter(|&n| matches(n)) {
            if let Some(st) = self.host.styles.elements.get(&n) {
                if st.box_style.display == Display::None
                    || st.inherited.visibility != Visibility::Visible
                {
                    continue;
                }
            }
            let (bounds, clipped) = node_bounds_and_clip(
                &self.host.paint_tree,
                dom,
                n,
                self.host.viewport,
                Point::ZERO,
                None,
            );
            if bounds.width > 0.0
                && bounds.height > 0.0
                && clipped.width >= 1.0
                && clipped.height >= 1.0
            {
                return true;
            }
        }
        false
    }
}
