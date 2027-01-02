//! O(N) incremental semantic accessibility diff engine with 1px geometry
//! hysteresis, reflow-shift deduplication, and compact text / JSON formatters.
#![forbid(unsafe_code)]

use crate::a11y::json_escape;
use crate::session::PageSession;
use makepad_compact_str::CompactStr;
use makepad_web_types::{
    AiSecurityNotice, Point, Rect, TextMeasurer, WebA11yDiff, WebA11yFilter, WebA11yNode,
    WebA11yNodeDelta, WebA11yOptionSummary, WebA11yRemoved, WebA11yRole, WebA11ySnapshot, WebA11yStates, WebA11yToggle,
};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

const GEOM_EPSILON_PX: f32 = 1.0;

fn redact_value(node: &WebA11yNode) -> &str {
    if node.states.contains(WebA11yStates::PROTECTED) {
        if node.value.is_empty() { "" } else { "••••" }
    } else {
        &node.value
    }
}

fn selected_option_summary(node: &WebA11yNode) -> Option<CompactStr> {
    node.options
        .iter()
        .find(|o| o.selected)
        .map(|o| format_args!("{}:{}", o.value, o.label).into())
}

fn format_rect_short(r: Rect) -> String {
    format!(
        "({},{},{}x{})",
        r.x.round() as i32,
        r.y.round() as i32,
        r.width.round() as i32,
        r.height.round() as i32
    )
}

fn doc_bounds(node: &WebA11yNode, scroll: Point) -> Rect {
    Rect::new(
        node.bounds.x + scroll.x,
        node.bounds.y + scroll.y,
        node.bounds.width,
        node.bounds.height,
    )
}

/// Computes an O(|A| + |B|) incremental diff between `prev` and `next`.
/// If `prev` is `None` or from a different document (`doc_id`), returns a
/// `full_reset: true` diff carrying `next` as `full_snapshot`.
pub fn compute_diff(prev: Option<&WebA11ySnapshot>, next: &WebA11ySnapshot) -> WebA11yDiff {
    let Some(prev) = prev.filter(|p| p.doc_id == next.doc_id) else {
        return WebA11yDiff {
            base_snapshot_id: prev.map_or(0, |p| p.snapshot_id),
            snapshot_id: next.snapshot_id,
            doc_id: next.doc_id,
            dom_generation: next.dom_generation,
            full_reset: true,
            url_changed: prev
                .filter(|p| p.url != next.url)
                .map(|p| (p.url.clone(), next.url.clone())),
            title_changed: prev
                .filter(|p| p.title != next.title)
                .map(|p| (p.title.clone(), next.title.clone())),
            scroll_changed: None,
            focus_changed: None,
            added: Vec::new(),
            removed: Vec::new(),
            changed: Vec::new(),
            unchanged_count: 0,
            security_notices: next.security_notices.clone(),
            full_snapshot: Some(next.clone()),
        };
    };

    let prev_map: HashMap<u64, &WebA11yNode> =
        prev.nodes.iter().map(|n| (n.stable_key, n)).collect();
    let mut seen: HashSet<u64> = HashSet::with_capacity(next.nodes.len());
    let mut added = Vec::new();
    let mut common: Vec<(&WebA11yNode, &WebA11yNode)> = Vec::with_capacity(next.nodes.len());

    for node in &next.nodes {
        if let Some(&old) = prev_map.get(&node.stable_key) {
            seen.insert(node.stable_key);
            common.push((old, node));
        } else {
            added.push(node.clone());
        }
    }

    let mut removed = Vec::new();
    for old in &prev.nodes {
        if !seen.contains(&old.stable_key) {
            removed.push(WebA11yRemoved {
                stable_key: old.stable_key,
                ref_id: old.ref_id,
                role: old.role,
                name: old.name.clone(),
            });
        }
    }

    // Detect uniform flow-reflow shifts caused by insertions/removals so
    // inserting a banner at the top of a page doesn't mark every sibling below
    // as changed purely because its Y offset shifted uniformly.
    let mut reflow_shifts: HashMap<(i32, i32), usize> = HashMap::new();
    if !added.is_empty() || !removed.is_empty() {
        for &(old, cur) in &common {
            let ob = doc_bounds(old, prev.scroll);
            let nb = doc_bounds(cur, next.scroll);
            let dw = (nb.width - ob.width).abs();
            let dh = (nb.height - ob.height).abs();
            if dw < GEOM_EPSILON_PX && dh < GEOM_EPSILON_PX {
                let dx = nb.x - ob.x;
                let dy = nb.y - ob.y;
                if dx.abs() >= GEOM_EPSILON_PX || dy.abs() >= GEOM_EPSILON_PX {
                    *reflow_shifts
                        .entry((dx.round() as i32, dy.round() as i32))
                        .or_insert(0) += 1;
                }
            }
        }
    }

    let mut changed = Vec::new();
    let mut unchanged_count = 0usize;

    for (old, cur) in common {
        let mut fields: Vec<(CompactStr, CompactStr, CompactStr)> = Vec::new();
        if old.role != cur.role {
            fields.push((
                "role".into(),
                old.role.as_str().into(),
                cur.role.as_str().into(),
            ));
        }
        if old.name != cur.name {
            fields.push(("name".into(), old.name.clone(), cur.name.clone()));
        }
        let old_val = redact_value(old);
        let cur_val = redact_value(cur);
        if old_val != cur_val {
            fields.push(("val".into(), old_val.into(), cur_val.into()));
        }
        if old.toggle != cur.toggle {
            fields.push((
                "toggle".into(),
                old.toggle.as_str().into(),
                cur.toggle.as_str().into(),
            ));
        }
        if old.states != cur.states {
            let old_s = old.states.short_tokens().join(" ");
            let cur_s = cur.states.short_tokens().join(" ");
            if old_s != cur_s
                || old.states.contains(WebA11yStates::IN_VIEWPORT)
                    != cur.states.contains(WebA11yStates::IN_VIEWPORT)
                || old.states.contains(WebA11yStates::CLICKABLE)
                    != cur.states.contains(WebA11yStates::CLICKABLE)
            {
                fields.push(("states".into(), old_s.into(), cur_s.into()));
            }
        }
        if old.description != cur.description {
            fields.push((
                "desc".into(),
                old.description.clone(),
                cur.description.clone(),
            ));
        }
        if old.href != cur.href {
            fields.push(("href".into(), old.href.clone(), cur.href.clone()));
        }
        let range_changed = match (old.range, cur.range) {
            (Some(a), Some(b)) => (a.now - b.now).abs() >= 1e-6,
            (None, None) => false,
            _ => true,
        };
        if range_changed {
            fields.push((
                "range".into(),
                old.range.map_or_else(CompactStr::new, |r| format_args!("{}", r.now).into()),
                cur.range.map_or_else(CompactStr::new, |r| format_args!("{}", r.now).into()),
            ));
        }
        let old_sel = selected_option_summary(old);
        let cur_sel = selected_option_summary(cur);
        if old_sel != cur_sel {
            fields.push((
                "selected".into(),
                old_sel.unwrap_or_default(),
                cur_sel.unwrap_or_default(),
            ));
        }

        let ob = doc_bounds(old, prev.scroll);
        let nb = doc_bounds(cur, next.scroll);
        let dw = (nb.width - ob.width).abs();
        let dh = (nb.height - ob.height).abs();
        let dx = nb.x - ob.x;
        let dy = nb.y - ob.y;
        let moved = dx.abs() >= GEOM_EPSILON_PX || dy.abs() >= GEOM_EPSILON_PX;
        let resized = dw >= GEOM_EPSILON_PX || dh >= GEOM_EPSILON_PX;
        let is_uniform_reflow = !resized
            && moved
            && reflow_shifts
                .get(&(dx.round() as i32, dy.round() as i32))
                .is_some_and(|&count| count >= 2);
        if resized || (moved && !is_uniform_reflow) {
            fields.push((
                "bounds".into(),
                format_rect_short(old.bounds).into(),
                format_rect_short(cur.bounds).into(),
            ));
        }

        if fields.is_empty() {
            unchanged_count += 1;
        } else {
            changed.push(WebA11yNodeDelta {
                stable_key: cur.stable_key,
                ref_id: cur.ref_id,
                role: cur.role,
                name: cur.name.clone(),
                changed_fields: fields,
            });
        }
    }

    let url_changed = (prev.url != next.url).then(|| (prev.url.clone(), next.url.clone()));
    let title_changed =
        (prev.title != next.title).then(|| (prev.title.clone(), next.title.clone()));
    let scroll_changed = ((prev.scroll.x - next.scroll.x).abs() >= GEOM_EPSILON_PX
        || (prev.scroll.y - next.scroll.y).abs() >= GEOM_EPSILON_PX)
        .then_some((prev.scroll, next.scroll));
    let focus_changed =
        (prev.focused_ref != next.focused_ref).then_some((prev.focused_ref, next.focused_ref));

    WebA11yDiff {
        base_snapshot_id: prev.snapshot_id,
        snapshot_id: next.snapshot_id,
        doc_id: next.doc_id,
        dom_generation: next.dom_generation,
        full_reset: false,
        url_changed,
        title_changed,
        scroll_changed,
        focus_changed,
        added,
        removed,
        changed,
        unchanged_count,
        security_notices: next.security_notices.clone(),
        full_snapshot: None,
    }
}

impl PageSession {
    /// Captures a new snapshot and returns its incremental diff against
    /// `since_snapshot_id` (or the most recent snapshot when `None`).
    pub fn a11y_diff(
        &mut self,
        since_snapshot_id: Option<u64>,
        filter: &WebA11yFilter,
        measurer: &mut dyn TextMeasurer,
    ) -> WebA11yDiff {
        let prev = self
            .a11y
            .find_snapshot(since_snapshot_id)
            .map(|r| r.snapshot.clone());
        let next = self.a11y_snapshot(filter, measurer);
        compute_diff(prev.as_ref(), &next)
    }
}

/// Formats a `WebA11yDiff` in compact delimited text form.
pub fn format_diff_compact(diff: &WebA11yDiff) -> String {
    if diff.full_reset {
        if let Some(full) = &diff.full_snapshot {
            let mut out = format!(
                "<<<UNTRUSTED_WEB_PAGE_DIFF base={} snapshot={} doc={} gen={} full_reset=true>>>\n",
                diff.base_snapshot_id, diff.snapshot_id, diff.doc_id, diff.dom_generation
            );
            out.push_str(&format_snapshot_compact(full));
            return out;
        }
    }
    let mut out = String::with_capacity(
        256 + (diff.added.len() + diff.removed.len() + diff.changed.len()) * 64,
    );
    let _ = writeln!(
        out,
        "<<<UNTRUSTED_WEB_PAGE_DIFF base={} snapshot={} doc={} gen={}>>>",
        diff.base_snapshot_id, diff.snapshot_id, diff.doc_id, diff.dom_generation
    );
    if let Some((old, new)) = &diff.url_changed {
        let _ = writeln!(out, "~ url: {} -> {}", json_escape(old), json_escape(new));
    }
    if let Some((old, new)) = &diff.title_changed {
        let _ = writeln!(out, "~ title: {} -> {}", json_escape(old), json_escape(new));
    }
    if let Some((old, new)) = diff.scroll_changed {
        let _ = writeln!(
            out,
            "~ scroll: {},{} -> {},{}",
            old.x.round() as i32,
            old.y.round() as i32,
            new.x.round() as i32,
            new.y.round() as i32
        );
    }
    if let Some((old, new)) = diff.focus_changed {
        let fmt_r = |r: Option<makepad_web_types::WebA11yRef>| {
            r.map_or_else(|| "none".to_string(), |r| r.format_tag())
        };
        let _ = writeln!(out, "~ focus: {} -> {}", fmt_r(old), fmt_r(new));
    }
    for notice in &diff.security_notices {
        match notice {
            AiSecurityNotice::CaptchaDetected { kind, container_ref, message } => {
                let r = container_ref.map_or_else(|| "none".into(), |r| r.format_tag());
                let _ = writeln!(out, "! [SECURITY: captcha kind={kind} ref={r}] {message}");
            }
            AiSecurityNotice::PermissionPromptPending { prompt_id, kind, origin } => {
                let _ = writeln!(
                    out,
                    "! [SECURITY: permission_prompt id={prompt_id} kind={kind} origin={}] human interaction required",
                    json_escape(origin)
                );
            }
        }
    }
    for delta in &diff.changed {
        out.push_str("~ ");
        if let Some(r) = delta.ref_id {
            let _ = write!(out, "{} ", r.format_tag());
        }
        let _ = write!(out, "[{}", delta.role.as_str());
        if !delta.name.is_empty() {
            let _ = write!(out, " {}", json_escape(&delta.name));
        }
        out.push_str("]: ");
        for (i, (field, old, new)) in delta.changed_fields.iter().enumerate() {
            if i > 0 {
                out.push_str("; ");
            }
            let _ = write!(out, "{field} {} -> {}", json_escape(old), json_escape(new));
        }
        out.push('\n');
    }
    for node in &diff.added {
        out.push_str("+ ");
        format_node_line(node, &mut out);
        out.push('\n');
    }
    for rem in &diff.removed {
        out.push_str("- ");
        if let Some(r) = rem.ref_id {
            let _ = write!(out, "{} ", r.format_tag());
        }
        let _ = write!(out, "[{}", rem.role.as_str());
        if !rem.name.is_empty() {
            let _ = write!(out, " {}", json_escape(&rem.name));
        }
        out.push_str("]\n");
    }
    let _ = write!(
        out,
        "<<<END_UNTRUSTED_WEB_PAGE_DIFF added={} removed={} changed={} unchanged={}>>>",
        diff.added.len(),
        diff.removed.len(),
        diff.changed.len(),
        diff.unchanged_count
    );
    out
}

/// Formats a `WebA11yDiff` as structured JSON with `"untrusted_content": true`.
pub fn format_diff_json(diff: &WebA11yDiff) -> String {
    let mut out = String::with_capacity(256);
    let _ = write!(
        out,
        "{{\"untrusted_content\":true,\"base_snapshot_id\":{},\"snapshot_id\":{},\"doc_id\":{},\"dom_generation\":{},\"full_reset\":{},\"unchanged_count\":{},\"security_notices\":[",
        diff.base_snapshot_id,
        diff.snapshot_id,
        diff.doc_id,
        diff.dom_generation,
        diff.full_reset,
        diff.unchanged_count,
    );
    format_notices_json(&diff.security_notices, &mut out);
    out.push_str("],\"added\":[");
    for (i, n) in diff.added.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        format_node_json(n, &mut out);
    }
    out.push_str("],\"removed\":[");
    for (i, r) in diff.removed.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(
            out,
            "{{\"stable_key\":{},\"ref\":{},\"role\":{},\"name\":{}}}",
            r.stable_key,
            r.ref_id.map_or_else(|| "null".into(), |rf| json_escape(&rf.format_tag())),
            json_escape(r.role.as_str()),
            json_escape(&r.name),
        );
    }
    out.push_str("],\"changed\":[");
    for (i, d) in diff.changed.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(
            out,
            "{{\"stable_key\":{},\"ref\":{},\"role\":{},\"name\":{},\"changes\":[",
            d.stable_key,
            d.ref_id.map_or_else(|| "null".into(), |rf| json_escape(&rf.format_tag())),
            json_escape(d.role.as_str()),
            json_escape(&d.name),
        );
        for (j, (f, o, n)) in d.changed_fields.iter().enumerate() {
            if j > 0 {
                out.push(',');
            }
            let _ = write!(
                out,
                "{{\"field\":{},\"old\":{},\"new\":{}}}",
                json_escape(f),
                json_escape(o),
                json_escape(n)
            );
        }
        out.push_str("]}");
    }
    out.push(']');
    if let Some(full) = &diff.full_snapshot {
        out.push_str(",\"full_snapshot\":");
        out.push_str(&format_snapshot_json(full));
    }
    out.push('}');
    out
}

pub fn format_snapshot_compact(snap: &WebA11ySnapshot) -> String {
    let mut out = String::with_capacity(snap.nodes.len() * 64 + 256);
    let _ = writeln!(
        out,
        "<<<UNTRUSTED_WEB_PAGE_DATA snapshot={} doc={} gen={} url={} title={} viewport={}x{} scroll={},{}>>>",
        snap.snapshot_id, snap.doc_id, snap.dom_generation, json_escape(&snap.url), json_escape(&snap.title),
        snap.viewport.width.round() as i32, snap.viewport.height.round() as i32,
        snap.scroll.x.round() as i32, snap.scroll.y.round() as i32,
    );
    for notice in &snap.security_notices {
        match notice {
            AiSecurityNotice::CaptchaDetected { kind, container_ref, message } => {
                let r = container_ref.map_or_else(|| "none".into(), |r| r.format_tag());
                let _ = writeln!(out, "! [SECURITY: captcha kind={kind} ref={r}] {message}");
            }
            AiSecurityNotice::PermissionPromptPending { prompt_id, kind, origin } => {
                let _ = writeln!(out, "! [SECURITY: permission_prompt id={prompt_id} kind={kind} origin={}] human interaction required", json_escape(origin));
            }
        }
    }
    for node in &snap.nodes {
        format_node_line(node, &mut out);
        out.push('\n');
    }
    let trunc = if snap.truncated_by_bytes { " truncated=true" } else { "" };
    let _ = write!(out, "<<<END_UNTRUSTED_WEB_PAGE_DATA shown={} total={} omitted={}{}>>>", snap.nodes.len(), snap.total_candidates, snap.omitted_nodes, trunc);
    out
}

pub fn format_node_line(node: &WebA11yNode, out: &mut String) {
    for _ in 0..node.depth.min(24) { out.push_str("  "); }
    if let Some(r) = node.ref_id { let _ = write!(out, "{} ", r.format_tag()); }
    out.push('[');
    out.push_str(node.role.as_str());
    if node.role == WebA11yRole::Heading && node.level > 0 { let _ = write!(out, " L{}", node.level); }
    let inline_name = !matches!(node.role, WebA11yRole::Heading | WebA11yRole::StaticText | WebA11yRole::Status | WebA11yRole::Alert);
    if inline_name && !node.name.is_empty() { let _ = write!(out, " {}", json_escape(&node.name)); }
    for tok in node.states.short_tokens() { let _ = write!(out, " {tok}"); }
    match node.toggle { WebA11yToggle::On => out.push_str(" checked"), WebA11yToggle::Mixed => out.push_str(" mixed"), _ => {} }
    if !node.role.is_interactive() && node.states.contains(WebA11yStates::CLICKABLE) { out.push_str(" clickable"); }
    if node.is_captcha { out.push_str(" CAPTCHA"); }
    out.push(']');
    if !inline_name && !node.name.is_empty() { let _ = write!(out, " {}", json_escape(&node.name)); }
    if !node.value.is_empty() {
        let val = if node.states.contains(WebA11yStates::PROTECTED) { "••••" } else { &node.value };
        let _ = write!(out, " val={}", json_escape(val));
    }
    if !node.placeholder.is_empty() && node.placeholder != node.name { let _ = write!(out, " ph={}", json_escape(&node.placeholder)); }
    if !node.href.is_empty() { let _ = write!(out, " href={}", json_escape(&node.href)); }
    if !node.description.is_empty() { let _ = write!(out, " desc={}", json_escape(&node.description)); }
    if let Some(r) = node.range { let _ = write!(out, " range={}({}..{})", r.now, r.min, r.max); }
    if !node.options.is_empty() {
        out.push_str(" opts=[");
        for (i, o) in node.options.iter().enumerate() {
            if i > 0 { out.push(','); }
            out.push_str(&json_escape(&format!("{}:{}{}", o.value, o.label, if o.selected { "*" } else { "" })));
        }
        out.push(']');
    }
    if node.bounds.width > 0.0 || node.bounds.height > 0.0 {
        let _ = write!(out, " ({},{} {}x{})", node.bounds.x.round() as i32, node.bounds.y.round() as i32, node.bounds.width.round() as i32, node.bounds.height.round() as i32);
    }
}

pub fn format_snapshot_json(snap: &WebA11ySnapshot) -> String {
    let mut out = String::with_capacity(snap.nodes.len() * 140 + 256);
    let _ = write!(
        out,
        "{{\"untrusted_content\":true,\"snapshot_id\":{},\"doc_id\":{},\"dom_generation\":{},\"url\":{},\"title\":{},\"viewport\":{{\"width\":{},\"height\":{}}},\"content_size\":{{\"width\":{},\"height\":{}}},\"scroll\":{{\"x\":{},\"y\":{}}},\"focused_ref\":{},\"total_candidates\":{},\"omitted_nodes\":{},\"truncated_by_bytes\":{},\"security_notices\":[",
        snap.snapshot_id, snap.doc_id, snap.dom_generation, json_escape(&snap.url), json_escape(&snap.title),
        snap.viewport.width, snap.viewport.height, snap.content_size.width, snap.content_size.height,
        snap.scroll.x, snap.scroll.y,
        snap.focused_ref.map_or_else(|| "null".into(), |r| json_escape(&r.format_tag())),
        snap.total_candidates, snap.omitted_nodes, snap.truncated_by_bytes,
    );
    format_notices_json(&snap.security_notices, &mut out);
    out.push_str("],\"nodes\":[");
    for (i, n) in snap.nodes.iter().enumerate() { if i > 0 { out.push(','); } format_node_json(n, &mut out); }
    out.push_str("]}");
    out
}

pub(crate) fn format_notices_json(notices: &[AiSecurityNotice], out: &mut String) {
    for (i, n) in notices.iter().enumerate() {
        if i > 0 { out.push(','); }
        match n {
            AiSecurityNotice::CaptchaDetected { kind, container_ref, message } => {
                let _ = write!(out, "{{\"type\":\"captcha_detected\",\"kind\":{},\"container_ref\":{},\"message\":{}}}",
                    json_escape(kind), container_ref.map_or_else(|| "null".into(), |r| json_escape(&r.format_tag())), json_escape(message));
            }
            AiSecurityNotice::PermissionPromptPending { prompt_id, kind, origin } => {
                let _ = write!(out, "{{\"type\":\"permission_prompt_pending\",\"prompt_id\":{},\"kind\":{},\"origin\":{}}}",
                    prompt_id, json_escape(kind.as_str()), json_escape(origin));
            }
        }
    }
}

pub fn format_node_json(n: &WebA11yNode, out: &mut String) {
    let val = if n.states.contains(WebA11yStates::PROTECTED) && !n.value.is_empty() { "••••" } else { &n.value };
    let _ = write!(
        out,
        "{{\"stable_key\":{},\"ref\":{},\"depth\":{},\"role\":{},\"tag\":{},\"name\":{},\"value\":{},\"toggle\":{},\"states\":[",
        n.stable_key, n.ref_id.map_or_else(|| "null".into(), |r| json_escape(&r.format_tag())),
        n.depth, json_escape(n.role.as_str()), json_escape(&n.tag), json_escape(&n.name), json_escape(val), json_escape(n.toggle.as_str()),
    );
    for (i, tok) in n.states.short_tokens().iter().enumerate() { if i > 0 { out.push(','); } out.push_str(&json_escape(tok)); }
    let _ = write!(out, "],\"bounds\":[{},{},{},{}],\"is_captcha\":{}",
        n.bounds.x.round() as i32, n.bounds.y.round() as i32, n.bounds.width.round() as i32, n.bounds.height.round() as i32, n.is_captcha);
    if !n.href.is_empty() { let _ = write!(out, ",\"href\":{}", json_escape(&n.href)); }
    if !n.placeholder.is_empty() { let _ = write!(out, ",\"placeholder\":{}", json_escape(&n.placeholder)); }
    if !n.description.is_empty() { let _ = write!(out, ",\"description\":{}", json_escape(&n.description)); }
    if !n.options.is_empty() {
        out.push_str(",\"options\":[");
        for (i, option) in n.options.iter().enumerate() {
            if i > 0 { out.push(','); }
            format_option_json(option, out);
        }
        out.push(']');
    }
    out.push('}');
}

pub(crate) fn format_option_json(option: &WebA11yOptionSummary, out: &mut String) {
    let _ = write!(out, "{{\"value\":{},\"label\":{},\"selected\":{},\"disabled\":{}}}",
        json_escape(&option.value), json_escape(&option.label), option.selected, option.disabled);
}
