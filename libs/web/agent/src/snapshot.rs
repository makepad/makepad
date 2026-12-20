use crate::*;
use makepad_strict_json::{obj, s, Value};
use makepad_web_runtime::{CommittedFrame, a11y::{format_node_compact, format_node_json, OptionCursor}};
use std::collections::{HashMap, HashSet, VecDeque};
use wt::{EmbeddedSurfacePlacement, Point, Rect, WebA11yNode};

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum SnapshotFormat { #[default] Compact, Json }

#[derive(Clone, Debug)]
pub struct SnapshotOptions {
    pub filter: wt::WebA11yFilter,
    pub format: SnapshotFormat,
    pub since_snapshot_id: Option<u64>,
    pub max_bytes: usize,
}

impl Default for SnapshotOptions {
    fn default() -> Self {
        let filter = wt::WebA11yFilter::default();
        Self { max_bytes: filter.limits.max_snapshot_bytes, filter, format: SnapshotFormat::Compact, since_snapshot_id: None }
    }
}

#[derive(Clone, Debug)]
pub struct ElementRef {
    pub target: TargetAddress,
    pub snapshot_id: u64,
    pub ref_id: wt::WebA11yRef,
    pub bounds: Rect,
    pub tag: String,
}

impl ElementRef {
    pub fn locator(&self) -> wt::AiLocator {
        wt::AiLocator::Ref { ref_id: self.ref_id, snapshot_id: Some(self.snapshot_id) }
    }
}

#[derive(Debug)]
pub struct SnapshotPage {
    pub snapshot_id: u64,
    pub body: Tainted<String>,
    pub refs: Vec<ElementRef>,
    pub next: Option<SnapshotCursor>,
    pub truncated_options: usize,
    pub omitted_nodes: usize,
}

#[derive(Debug)]
struct Row {
    text: String,
    element: Option<ElementRef>,
    option: bool,
}

/// Owned continuation of a specific response. A client cannot supply an
/// arbitrary offset, switch frames or enlarge the original query scope.
#[derive(Debug)]
pub struct SnapshotCursor {
    target: TargetAddress,
    snapshot_id: u64,
    options: SnapshotOptions,
    rows: VecDeque<Row>,
    pending_options: usize,
    more: Option<OptionCursor>,
    omitted_nodes: usize,
    frames: Vec<(TargetAddress, u64)>,
}

pub(crate) struct View {
    pub target: TargetAddress,
    pub commit: CommittedFrame,
    pub parent: Option<usize>,
    pub placement: Option<EmbeddedSurfacePlacement>,
    pub prefix: u64,
}

pub(crate) fn clip(r: Rect, bounds: Rect) -> Rect {
    let (x, y) = (r.x.max(bounds.x), r.y.max(bounds.y));
    Rect::new(x, y, (r.right().min(bounds.right()) - x).max(0.), (r.bottom().min(bounds.bottom()) - y).max(0.))
}

/// Applies one committed embedding transform. No DOM or layout access.
pub fn project_node(node: &mut WebA11yNode, p: &EmbeddedSurfacePlacement) -> bool {
    if p.effective_opacity <= 0. || p.hit_test_exempt { return false; }
    let m = p.transform_to_parent.map(f64::from);
    let Some(bounds) = makepad_web_paint::projected_bounds(&m, node.bounds) else { return false };
    let Some(visible) = makepad_web_paint::projected_bounds(&m, node.clipped_bounds) else { return false };
    let visible = clip(visible, p.visible_clip_rect);
    if visible.width <= 0. || visible.height <= 0. { return false; }
    node.bounds = clip(bounds, p.visible_clip_rect);
    node.clipped_bounds = visible;
    node.hit_point = node.hit_point.and_then(|pt| {
        let project = |i: usize| m[i] * f64::from(pt.x) + m[4 + i] * f64::from(pt.y) + m[12 + i];
        let w = project(3);
        let point = Point::new((project(0) / w) as f32, (project(1) / w) as f32);
        (w > 0. && visible.contains(point)).then_some(point)
    });
    true
}

pub(crate) fn project(views: &[View], mut index: usize, node: &mut WebA11yNode) -> bool {
    while let Some(placement) = views[index].placement {
        if !project_node(node, &placement) { return false; }
        let Some(parent) = views[index].parent else { break };
        index = parent;
    }
    true
}

impl<H: BrowserHost> AgentEngine<H> {
    pub(crate) fn views(&self, t: &TargetAddress, children: bool) -> Result<Vec<View>, Error> {
        let tree = self.validate(t)?;
        let frames: HashMap<_, _> = tree.frames.iter().map(|f| (f.surface_id, f)).collect();
        let mut pending = VecDeque::from([(t.clone(), None, None)]);
        let mut seen = HashSet::new();
        let mut views = Vec::new();
        while let Some((target, parent, placement)) = pending.pop_front() {
            if !seen.insert(target.frame_id) { return Err(Error::Stale); }
            let commit = self.host.latest_frame(t.context_id, t.tab_id, target.frame_id)?.ok_or(Error::Stale)?;
            if commit.doc_incarnation != target.doc_incarnation.0
                || frames.get(&commit.surface_id).is_none_or(|f| f.frame_id != target.frame_id) {
                return Err(Error::Stale);
            }
            if children {
                for p in &commit.embedded_surfaces {
                    if p.effective_opacity <= 0. || p.visible_clip_rect.width <= 0. || p.visible_clip_rect.height <= 0. {
                        continue;
                    }
                    let child = frames.get(&p.surface_id).ok_or(Error::Stale)?;
                    if child.parent_frame_id != Some(target.frame_id) { return Err(Error::Stale); }
                    target.session_id.0.policy.check(&child.url)?;
                    let address = TargetAddress {
                        frame_id: child.frame_id, doc_incarnation: child.doc_incarnation, ..t.clone()
                    };
                    pending.push_back((address, Some(views.len()), Some(*p)));
                }
            }
            let prefix = if tree.root_frame_id == target.frame_id { 0 } else { target.frame_id.0 };
            views.push(View { target, commit, parent, placement, prefix });
        }
        Ok(views)
    }

    pub fn snapshot(&self, t: &TargetAddress, options: SnapshotOptions) -> Result<SnapshotPage, Error> {
        let views = self.views(t, options.filter.root.is_none())?;
        self.snapshot_views(t, options, &views)
    }

    /// For embedders which host a child in a separate tab. Only a surface
    /// already bound in the parent's commit may place the addressed child.
    pub fn snapshot_embedded(&self, parent: &CommittedFrame, child: &TargetAddress, options: SnapshotOptions)
        -> Result<SnapshotPage, Error>
    {
        let mut views = self.views(child, options.filter.root.is_none())?;
        let surface = views[0].commit.surface_id;
        let placement = parent.embedded_surfaces.iter().find(|p| p.surface_id == surface).ok_or(Error::Stale)?;
        views[0].placement = Some(*placement);
        views[0].prefix = placement.frame_id;
        self.snapshot_views(child, options, &views)
    }

    fn snapshot_views(&self, t: &TargetAddress, options: SnapshotOptions, views: &[View]) -> Result<SnapshotPage, Error> {
        if options.filter.limits.max_nodes == 0 { return Err(Error::Invalid("empty node budget")); }
        let mut cursor = SnapshotCursor {
            target: t.clone(), snapshot_id: 0, rows: VecDeque::new(), pending_options: 0,
            more: None, omitted_nodes: 0, options, frames: Vec::new(),
        };
        for (index, view) in views.iter().enumerate() {
            let frame = view.target.frame_id;
            let mut filter = cursor.options.filter.clone();
            // The wire has its own safety budget. Paginate the serialized
            // representation independently, including individual options.
            filter.limits = wt::AiContentLimits {
                max_nodes: usize::MAX, max_snapshot_bytes: usize::MAX, ..filter.limits
            }.clamped();
            let snap = if let Some(base) = cursor.options.since_snapshot_id.filter(|_| index == 0) {
                let mut diff = self.host.a11y_diff(t.context_id, t.tab_id, frame, Some(base), filter)?;
                cursor.snapshot_id = diff.snapshot_id;
                if let Some(snap) = diff.full_snapshot.take() { snap } else {
                    cursor.frames.push((view.target.clone(), diff.dom_generation));
                    let added = std::mem::take(&mut diff.added);
                    cursor.diff(diff, view);
                    for node in added { cursor.node(node, view, cursor.snapshot_id); }
                    continue;
                }
            } else {
                self.host.a11y_snapshot(t.context_id, t.tab_id, frame, filter)?
            };
            cursor.frames.push((view.target.clone(), snap.dom_generation));
            if index == 0 {
                cursor.snapshot_id = snap.snapshot_id;
                if cursor.options.filter.root.is_some() { cursor.more = OptionCursor::from_snapshot(&snap); }
            }
            if cursor.more.is_none() { cursor.omitted_nodes += snap.omitted_nodes; }
            let data = obj(vec![("frame", s(format!("f{}", view.prefix))), ("url", s(snap.url)), ("title", s(snap.title)),
                ("security_notices", Value::Arr(mcp::notices(&snap.security_notices, Some(view.prefix)))),
                ("snapshot_id", mcp::integer(snap.snapshot_id))]);
            cursor.row(data.to_json());
            for mut node in snap.nodes {
                if project(views, index, &mut node) { cursor.node(node, view, snap.snapshot_id); }
            }
        }
        self.continue_snapshot(cursor)
    }

    pub fn continue_snapshot(&self, mut cursor: SnapshotCursor) -> Result<SnapshotPage, Error> {
        self.authorize(&cursor.target.session_id, cursor.target.context_id)?;
        for (t, generation) in &cursor.frames {
            if self.host.a11y_settle_status(t.context_id, t.tab_id, t.frame_id)?.dom_generation != *generation {
                return Err(Error::Stale);
            }
        }
        self.validate_frames(&cursor.target, cursor.frames.iter().map(|(target, _)| target))?;
        if cursor.rows.is_empty() {
            let next = cursor.more.take().ok_or(Error::Stale)?;
            cursor.options.filter.root = Some(next.root);
            cursor.options.since_snapshot_id = None;
            return self.snapshot(&cursor.target, cursor.options);
        }
        cursor.page()
    }
}

impl SnapshotCursor {
    fn row(&mut self, text: String) {
        self.rows.push_back(Row { text, element: None, option: false });
    }

    fn node(&mut self, mut node: WebA11yNode, view: &View, snapshot_id: u64) {
        let options = std::mem::take(&mut node.options);
        let mut text = String::new();
        match self.options.format {
            SnapshotFormat::Compact => format_node_compact(&node, &mut text),
            SnapshotFormat::Json => format_node_json(&node, &mut text),
        }
        let element = node.ref_id.map(|ref_id| {
            let tag = format!("f{}:e{}", view.prefix, ref_id.0);
            text = text.replacen(&ref_id.format_tag(), &tag, 1);
            ElementRef { target: view.target.clone(), snapshot_id, ref_id, bounds: node.clipped_bounds, tag }
        });
        let owner = element.as_ref().map(|e| e.tag.clone()).unwrap_or_default();
        self.rows.push_back(Row { text, element, option: false });
        self.pending_options += options.len();
        for option in options {
            let text = obj(vec![("select", s(&owner)), ("label", s(option.label)), ("value", s(option.value)),
                ("selected", Value::Bool(option.selected)), ("disabled", Value::Bool(option.disabled))]).to_json();
            self.rows.push_back(Row { text, element: None, option: true });
        }
    }

    fn diff(&mut self, mut diff: wt::WebA11yDiff, view: &View) {
        let removed = std::mem::take(&mut diff.removed);
        let changed = std::mem::take(&mut diff.changed);
        self.row(makepad_web_runtime::format_diff_json(&diff));
        for n in removed {
            self.row(obj(vec![("removed", mcp::integer(n.stable_key)), ("name", s(n.name))]).to_json());
        }
        for n in changed {
            let tag = n.ref_id.map(|r| format!("f{}:e{}", view.prefix, r.0));
            let fields = n.changed_fields.into_iter().map(|(field, from, to)| Value::Arr(vec![s(field), s(from), s(to)])).collect();
            self.row(obj(vec![("changed", mcp::integer(n.stable_key)), ("ref", mcp::optional(tag, s)),
                ("fields", Value::Arr(fields))]).to_json());
        }
    }

    fn page(mut self) -> Result<SnapshotPage, Error> {
        let (start, sep, end) = match self.options.format {
            SnapshotFormat::Compact => ("<<<UNTRUSTED_WEB_PAGE_DATA>>>\n", "\n", "\n<<<END_UNTRUSTED_WEB_PAGE_DATA>>>"),
            SnapshotFormat::Json => ("{\"untrusted_content\":true,\"items\":[", ",", "]}"),
        };
        let mut text = String::from(start);
        let mut refs = Vec::new();
        let mut count = 0;
        while let Some(row) = self.rows.front() {
            let needed = text.len() + row.text.len() + end.len() + if count > 0 { sep.len() } else { 0 };
            if needed > self.options.max_bytes {
                if count == 0 { return Err(Error::Budget { minimum: needed }); }
                break;
            }
            let row = self.rows.pop_front().unwrap();
            if count > 0 { text.push_str(sep); }
            text.push_str(&row.text);
            if let Some(element) = row.element { refs.push(element); }
            if row.option { self.pending_options -= 1; }
            count += 1;
            if count >= self.options.filter.limits.max_nodes { break; }
        }
        text.push_str(end);
        let truncated_options = self.pending_options + self.more.as_ref().map_or(0, |c| c.truncated_options);
        Ok(SnapshotPage {
            snapshot_id: self.snapshot_id, body: Tainted(text), refs, truncated_options, omitted_nodes: self.omitted_nodes,
            next: (!self.rows.is_empty() || self.more.is_some()).then_some(self),
        })
    }
}
