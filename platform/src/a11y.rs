//! Draw-time semantic tree builder. This owns plain state, independent of a Cx or OS backend.
use crate::makepad_math::{dvec2, Mat4f, Rect};
use crate::{
    area::Area,
    cx::Cx,
    cx_api::{CxOsApi, CxOsOp},
    draw_list::DrawListId,
    window::WindowId,
};
use makepad_a11y::{
    query::Query,
    ActionRequest, ActionResult, Actions, Live, Node, NodeId, Notification, Role, States,
    TreeUpdate,
};
use relax_attr::relax;
use std::collections::{HashMap, HashSet};

type WindowKey = (usize, u64);
fn key(w: WindowId) -> WindowKey {
    (w.0, w.1)
}

#[derive(Default)]
struct Record {
    node: Node,
    next: Node,
    area: Area,
    list: Option<DrawListId>,
    redraw: u64,
    seen: u64,
    annotated: u64,
    parent: NodeId,
    children: Vec<NodeId>,
    drawn_children: Vec<NodeId>,
    alive: bool,
    emitted: bool,
    reachable: bool,
    semantic_parent: NodeId,
    depth: usize,
    owner: NodeId,
    part_key: u64,
    /// This part was retired by its owner and is dropped at the next build.
    retired: bool,
    /// The lookup frame that supplied this part; zero for ordinary draw-time parts.
    looked_up: u32,
    /// A part drawn as an area of its own (a list's row): its bounds, and whether it is
    /// offscreen, are that area's once the frame's turtles finish, as a widget's are. Empty:
    /// the part carries its own.
    drawn: Area,
    label_for: NodeId,
    generated_labels: Vec<NodeId>,
    /// The node's name is its tip's text (a nameless control in a tooltip).
    named_by_tip: bool,
    parts: HashMap<u64, NodeId>,
    /// Highest part index allocated by this owner, including keys it has retired.
    next_part: u32,
    drawn_parts: Vec<NodeId>,
    /// Where the node's area stood when its text geometry (absolute line boxes and glyph
    /// positions) was measured; see [`CxA11y::set_text_origin`].
    text_at: Option<[f32; 2]>,
}
#[derive(Default)]
struct WindowTree {
    records: HashMap<NodeId, Record>,
    links: HashSet<(NodeId, NodeId)>,
    root: NodeId,
    sent_root: NodeId,
    focus: NodeId,
    full: bool,
    ids: Vec<NodeId>,
    walk: Vec<(NodeId, NodeId, usize)>,
    /// (control, tip) pairs the frame's tips may name (scratch, reused).
    tipped: Vec<(NodeId, NodeId)>,
    update: TreeUpdate,
    bytes: Vec<u8>,
}
#[derive(Clone, Copy)]
struct Frame {
    id: NodeId,
    window: Option<WindowKey>,
    list: Option<DrawListId>,
}

/// Open semantic scopes and the parents to which a nested draw can attach children.
pub struct A11yUnwindMark {
    nodes: usize,
    windows: usize,
    parent: Option<Frame>,
    outside_changes: usize,
    suspended: Vec<Frame>,
    attachments: [Option<(WindowKey, NodeId, usize)>; 2],
}

/// Where a lookup request originated, and the number its acknowledgement must echo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LookupSource {
    /// A sequence from the app's native HAL semantic endpoint.
    Native(u32),
    /// A request number from the host's semantic endpoint.
    Host(u64),
}

#[derive(Default)]
pub struct CxA11y {
    pub on: bool,
    consumers: u32,
    text_geometry_disabled: bool,
    /// A virtual-clock lookup keeps the builder on until the next draw finishes.
    build_on_step: bool,
    frame: u64,
    windows: HashMap<WindowKey, WindowTree>,
    /// Highest part index reached by a dropped owner. New allocations start above it.
    part_floor: u32,
    stack: Vec<Frame>,
    suspended: Vec<Frame>,
    outside_windows: HashSet<NodeId>,
    // Nodes can first enter outside a window and then open their own window.
    // Remember membership changes so nested draws can restore that distinction.
    outside_changes: Vec<(NodeId, bool)>,
    // The previous root is needed if a window draw unwinds before end_window.
    window_stack: Vec<(WindowKey, NodeId)>,
    announcements: Vec<Notification>,
    pending: Option<(u64, ActionResult)>,
    requested_focus: NodeId,
    lookups: Vec<(LookupSource, Query, Option<(NodeId, u64)>)>,
    lookup_frame: u32,
    lookup_done: u32,
    host_lookups_done: Vec<u64>,
    snapshot: u32,
    host_snapshots: Vec<u64>,
    sticky: u32,
    /// Nodes whose path the widget layer could not name while they drew (`path_unknown`).
    paths_unknown: Vec<(WindowKey, NodeId)>,
    /// A path joined `paths_unknown` in the frame building now (`path_unknown`).
    paths_added: bool,
    /// No path joined `paths_unknown` in the last frame that built: each one there was asked
    /// again after a later frame than the one that found it, and stayed unnamed. A frame of an
    /// app that did not change names none of them ([`CxA11y::current`]).
    paths_settled: bool,
    /// The last frame that built the tree and covered the events before it (`frame_covers`): the
    /// app's event count once it drew (`Cx::event_id`) and the key focus it built with
    /// ([`Cx::a11y_tree_current`]). None before the first.
    built: Option<(u64, Area)>,
    /// The frame building now covers the events before it, so it may mark the tree built
    /// ([`Cx::a11y_begin_frame`]).
    frame_covers: bool,
}

/// Names a widget node's path (`Node::path`) after the frame drew, for nodes whose path the
/// widget layer could not name during the draw: `(cx, widget uid, its window's root uid)`.
static PATH_RESOLVER: std::sync::OnceLock<fn(&Cx, u64, u64) -> Option<String>> = std::sync::OnceLock::new();

/// The widget layer's path resolver (`PATH_RESOLVER`); the first one set stays.
pub fn set_path_resolver(resolve: fn(&Cx, u64, u64) -> Option<String>) {
    let _ = PATH_RESOLVER.set(resolve);
}

impl CxA11y {
    pub fn unwind_mark(&self) -> A11yUnwindMark {
        let parent = self.stack.last().copied();
        let attachments = [parent, self.suspended.last().copied()].map(|frame| {
            let frame = frame?;
            let window = frame.window?;
            let record = self.windows.get(&window)?.records.get(&frame.id)?;
            Some((window, frame.id, record.drawn_children.len()))
        });
        A11yUnwindMark {
            nodes: self.stack.len(),
            windows: self.window_stack.len(),
            parent,
            outside_changes: self.outside_changes.len(),
            // Re-entering a yielded ancestor can consume an existing suspension.
            suspended: self.suspended.clone(),
            attachments,
        }
    }

    /// Discard unfinished scopes and their attachments. A yielded node has already
    /// closed its token, so restoring the suspended context never ends a node.
    pub fn unwind_to(&mut self, mark: A11yUnwindMark) {
        self.stack.truncate(mark.nodes);
        while self.window_stack.len() > mark.windows {
            let (window, root) = self.window_stack.pop().unwrap();
            self.windows.get_mut(&window).unwrap().root = root;
        }
        if let (Some(top), Some(parent)) = (self.stack.last_mut(), mark.parent) {
            if top.id == parent.id {
                *top = parent;
            }
        }
        self.suspended = mark.suspended;
        while self.outside_changes.len() > mark.outside_changes {
            let (id, was_outside) = self.outside_changes.pop().unwrap();
            if was_outside {
                self.outside_windows.insert(id);
            } else {
                self.outside_windows.remove(&id);
            }
        }
        for (window, parent, count) in mark.attachments.into_iter().flatten() {
            let tree = self.windows.get_mut(&window).unwrap();
            let children = &mut tree.records.get_mut(&parent).unwrap().drawn_children;
            while children.len() > count {
                tree.links.remove(&(parent, children.pop().unwrap()));
            }
        }
    }

    /// The consumer bits (`makepad_a11y::consumer`) currently held.
    pub fn consumers(&self) -> u32 {
        self.consumers
    }

    /// Whether the local OS adapter uses text line boxes and glyph positions.
    pub fn set_text_geometry_enabled(&mut self, enabled: bool) {
        self.text_geometry_disabled = !enabled;
    }

    /// Remote consumers and explicit reads need full geometry even when the local
    /// adapter (the browser DOM mirror) only uses text content and selection.
    pub fn wants_text_geometry(&self) -> bool {
        !self.text_geometry_disabled
            || self.consumers & !makepad_a11y::consumer::OS != 0
            || !self.lookups.is_empty()
            || self.snapshot != 0
            || !self.host_snapshots.is_empty()
    }

    /// Returns true on activation; the owning Cx must then redraw every window.
    /// Off keeps the records so ids from the last snapshot still resolve through
    /// `action_owner`, `action_part_key` and `request_lookup` id terms and act; only building stops.
    pub fn set_consumers(&mut self, consumers: u32) -> bool {
        let activate = !self.on && consumers != 0;
        self.consumers = consumers;
        self.on = consumers != 0 || self.build_on_step;
        if !self.on {
            // Host waiters end through their own timeout or disconnect when building stops.
            self.lookups.clear();
            self.host_snapshots.clear();
            self.snapshot = 0;
            self.stack.clear();
            self.suspended.clear();
            self.outside_windows.clear();
            self.outside_changes.clear();
            self.window_stack.clear();
            self.announcements.clear();
            return false;
        }
        if activate {
            for w in self.windows.values_mut() {
                w.full = true;
            }
        }
        activate
    }
    /// Back on for `consumers` (not zero) over the records the last built frame left, while they
    /// are still the app's ([`Cx::a11y_tree_current`]): no window is rebuilt in full and no frame
    /// is owed; the next frame that draws builds on them as a builder that stayed on does.
    pub fn resume(&mut self, consumers: u32) {
        debug_assert!(consumers != 0, "resume needs a consumer");
        self.consumers = consumers;
        self.on = true;
    }
    /// The tree the last built frame published is still the app's: since that frame (its event
    /// count `event_id` once it drew, and the key focus `focus` it built with) no event reached
    /// the app, which may change what the tree shows without a redraw; no redraw waits; and
    /// nothing the builder holds waits for a frame (a lookup, a snapshot, an action's result, an
    /// announcement, a path still unnamed that no later frame has asked again).
    pub fn current(&self, event_id: u64, focus: Area, redraw_pending: bool) -> bool {
        self.built == Some((event_id, focus))
            && !redraw_pending
            && self.lookups.is_empty()
            && self.snapshot == 0
            && self.host_snapshots.is_empty()
            && self.pending.is_none()
            && self.announcements.is_empty()
            && (self.paths_unknown.is_empty() || self.paths_settled)
    }
    /// Requests one lookup frame while consumers are active; an empty query requests only
    /// a snapshot acknowledgement. A true result requires the caller to redraw every window.
    /// Invalid queries are logged and leave pending work intact.
    pub fn request_lookup(&mut self, source: LookupSource, query: &str) -> bool {
        if !self.on || source == LookupSource::Native(0) {
            return false;
        }
        if query.trim().is_empty() {
            match source {
                LookupSource::Native(seq) => self.snapshot = self.snapshot.max(seq),
                LookupSource::Host(req) => self.host_snapshots.push(req),
            }
            return true;
        }
        let query = match Query::parse(query) {
            Ok(query) => query,
            Err(error) => { crate::error!("semantic lookup: {error}"); return false; }
        };
        if !query.is_lookup() {
            return false;
        }
        let owner = query.id_term().and_then(|id| {
            if let Some(key) = self.action_part_key(id) {
                return Some((self.action_owner(id), key));
            }
            // An expired part's key-to-id mapping survives until the owner retires its parts.
            // Packed ids name that owner directly; overflow ids need a table search.
            if id.part_index() != 0 {
                let owner = NodeId::widget(id.uid());
                self.windows.values().find_map(|tree| {
                    tree.records.get(&owner)?.parts.iter()
                        .find_map(|(key, part)| (*part == id).then_some((owner, *key)))
                })
            } else {
                self.windows.values().find_map(|tree| {
                    tree.records.iter().find_map(|(owner, rec)| {
                        rec.parts.iter().find_map(|(key, part)| (*part == id).then_some((*owner, *key)))
                    })
                })
            }
        });
        if self.lookups.is_empty() {
            self.lookup_frame = self.lookup_frame.wrapping_add(1).max(1);
        }
        self.lookups.push((source, query, owner));
        true
    }
    /// Takes the completed lookup sequence once; zero means no acknowledgement is pending.
    pub fn take_lookup_done(&mut self) -> u32 {
        std::mem::take(&mut self.lookup_done)
    }
    /// Takes every completed host request once.
    pub fn take_host_lookups_done(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.host_lookups_done)
    }
    /// The lookups for the node being built: `(query, None)` asks for matching terms;
    /// `(query, Some(key))` asks only its resolved owner to refresh that stable part key.
    /// With no pending lookup the iterator makes a single emptiness check.
    pub fn lookups_for(&self, token: u32) -> impl Iterator<Item = (&Query, Option<u64>)> {
        self.lookups.iter().filter_map(move |(_, query, owner)| match owner {
            Some((owner, key)) => (self.stack[token as usize].id == *owner).then_some((query, Some(*key))),
            None => Some((query, None)),
        })
    }
    pub(crate) fn request_full(&mut self) {
        for w in self.windows.values_mut() { w.full = true; }
    }
    pub fn begin_frame(&mut self) {
        self.frame += 1;
        self.frame_covers = true;
        self.stack.clear();
        self.suspended.clear();
        self.outside_windows.clear();
        self.outside_changes.clear();
        self.window_stack.clear();
        for tree in self.windows.values_mut() {
            tree.links.clear();
        }
    }
    pub fn begin_window(&mut self, window: WindowId) {
        let key = key(window);
        let tree = self.windows.entry(key).or_insert_with(|| WindowTree {
            full: true,
            ..Default::default()
        });
        self.window_stack.push((key, tree.root));
        if let Some(frame) = self.stack.last_mut() {
            frame.window = Some(key);
            if self.outside_windows.remove(&frame.id) {
                self.outside_changes.push((frame.id, true));
            }
            tree.root = frame.id;
            Self::touch(tree, frame.id, NodeId::NONE, frame.list, self.frame);
        }
    }
    pub fn end_window(&mut self) {
        self.window_stack.pop();
    }
    pub fn window_root(&self, token: u32) -> u64 {
        self.stack[token as usize]
            .window
            .and_then(|w| self.windows.get(&w))
            .map_or(0, |w| w.root.uid())
    }
    /// A Window opens its own draw list after its WidgetRef has entered the builder.
    pub fn window_draw_list(&mut self, list: DrawListId) {
        if let Some(frame) = self.stack.last_mut() {
            frame.list = Some(list);
            if let Some(w) = frame.window {
                if let Some(rec) = self
                    .windows
                    .get_mut(&w)
                    .and_then(|w| w.records.get_mut(&frame.id))
                {
                    rec.list = Some(list);
                }
            }
        }
    }
    fn touch(
        tree: &mut WindowTree,
        id: NodeId,
        parent: NodeId,
        list: Option<DrawListId>,
        frame: u64,
    ) {
        let rec = tree.records.entry(id).or_default();
        if rec.seen != frame {
            rec.drawn_children.clear();
            rec.drawn_parts.clear();
            rec.text_at = None;
        }
        rec.seen = frame;
        rec.parent = parent;
        rec.list = list;
        if let Some(p) = tree.records.get_mut(&parent) {
            if tree.links.insert((parent, id)) {
                p.drawn_children.push(id);
            }
        }
    }
    /// Keep the yielded widget as the parent of content drawn by its caller between
    /// DrawStep entries. Its token still closes exactly once, on the current return.
    pub fn suspend_node(&mut self, token: u32) {
        let frame = self.stack[token as usize];
        if frame.window.is_some() {
            self.suspended.push(frame);
        }
    }
    pub fn begin_node(&mut self, uid: u64, list: Option<DrawListId>) -> u32 {
        let id = NodeId::widget(uid);
        let window = self.window_stack.last().map(|&(window, _)| window).or_else(|| {
            // A Root (or another caller outside all windows) can also resume a step.
            // It must not become a child of the yielded list merely by re-entering.
            (!self.outside_windows.contains(&id))
                .then(|| self.suspended.last().and_then(|f| f.window))
                .flatten()
        });
        if let Some(w) = window {
            let tree = self.windows.get_mut(&w).unwrap();
            while self
                .suspended
                .last()
                .is_some_and(|f| f.window == window && ancestor(tree, id, f.id))
            {
                self.suspended.pop();
            }
            let mut parent = self
                .stack
                .last()
                .filter(|f| f.window == window)
                .map_or(NodeId::NONE, |f| f.id);
            if let Some(suspended) = self.suspended.last().filter(|f| f.window == window) {
                if parent.is_none() || ancestor(tree, parent, suspended.id) {
                    parent = suspended.id;
                }
            }
            Self::touch(tree, id, parent, list, self.frame);
        }
        if window.is_none() && self.outside_windows.insert(id) {
            self.outside_changes.push((id, false));
        }
        let token = self.stack.len() as u32;
        self.stack.push(Frame { id, window, list });
        token
    }
    /// Where the node's area stands as its semantics measure its text. A widget's semantics run
    /// right after it draws, before the parents around it align their children, so its line
    /// boxes and glyph positions (absolute, unlike its bounds, which come from its area once
    /// every turtle has finished) would keep the place it was drawn at; `finish_frame` moves
    /// them as far as the area has moved since.
    pub fn set_text_origin(&mut self, token: u32, at: [f32; 2]) {
        let f = self.stack[token as usize];
        if let Some(rec) = f.window.and_then(|w| self.windows.get_mut(&w)).and_then(|t| t.records.get_mut(&f.id)) {
            rec.text_at = Some(at);
        }
    }
    /// Reuse the previous draw's strings and vectors. Semantics implementations overwrite the
    /// fields they own and compare strings before copying; class/path are computed only once.
    pub fn take_node(&mut self, token: u32) -> Node {
        let f = self.stack[token as usize];
        f.window
            .and_then(|w| self.windows.get_mut(&w))
            .and_then(|w| w.records.get_mut(&f.id))
            .map(|r| {
                let mut node = std::mem::take(&mut r.next);
                // The widget names its node itself; a tip's name is given again after the frame.
                if r.named_by_tip {
                    node.name.clear();
                }
                node
            })
            .unwrap_or_default()
    }
    pub fn end_node(&mut self, token: u32, mut node: Node, area: Area) {
        debug_assert_eq!(token as usize + 1, self.stack.len());
        let f = self.stack.pop().unwrap();
        let Some(w) = f.window else { return };
        let rec = self
            .windows
            .get_mut(&w)
            .unwrap()
            .records
            .get_mut(&f.id)
            .unwrap();
        node.id = f.id;
        rec.next = node;
        rec.area = area;
        rec.list = area.draw_list_id().or(f.list);
        let list = rec.list;
        let text_at = rec.text_at;
        let mut parts = std::mem::take(&mut rec.drawn_parts);
        let tree = self.windows.get_mut(&w).unwrap();
        for id in &parts {
            if let Some(part) = tree.records.get_mut(id) {
                part.area = area;
                part.list = list;
                if part.drawn.is_empty() {
                    part.text_at = text_at;
                }
            }
        }
        parts.clear();
        tree.records.get_mut(&f.id).unwrap().drawn_parts = parts;
    }
    /// Insert a non-widget child. Keys are stable application item identities, not draw indices.
    /// Overflow of the wire's 16-bit part field uses a fresh widget id from the same allocator;
    /// dispatch always resolves the owner, so large virtual collections do not truncate or collide.
    /// `drawn`: the area the part drew as, when it drew as one of its own (see [`Record::drawn`]).
    pub fn set_part(&mut self, token: u32, key: u64, parent_key: Option<u64>, node: Node, drawn: Area, alloc: impl FnOnce() -> u64) {
        self.set_part_inner(token, key, parent_key, node, drawn, 0, alloc);
    }
    /// Insert a lookup answer through the same stable ids and action routing as [`Self::set_part`].
    /// Its record stays until the next lookup replaces it, even across ordinary redraws.
    pub fn set_lookup_part(&mut self, token: u32, key: u64, parent_key: Option<u64>, node: Node, drawn: Area, alloc: impl FnOnce() -> u64) {
        if self.lookups.is_empty() { return; }
        self.set_part_inner(token, key, parent_key, node, drawn, self.lookup_frame, alloc);
    }
    /// The items under this owner's part keys changed meaning. Every part it has published stops
    /// answering actions at once, and the same keys get new node IDs when they are next drawn.
    /// The owner must redraw in the same step so child widgets under retired parts get their
    /// new parents. A cached child left under a retired part disappears until it draws again.
    pub fn retire_parts(&mut self, owner_uid: u64) {
        let owner = NodeId::widget(owner_uid);
        for tree in self.windows.values_mut() {
            let Some(record) = tree.records.get_mut(&owner) else { continue };
            for id in std::mem::take(&mut record.parts).into_values() {
                if let Some(part) = tree.records.get_mut(&id) {
                    part.retired = true;
                }
            }
        }
    }
    fn set_part_inner(&mut self, token: u32, key: u64, parent_key: Option<u64>, mut node: Node, drawn: Area, looked_up: u32, alloc: impl FnOnce() -> u64) {
        let f = self.stack[token as usize];
        let Some(w) = f.window else { return };
        let mut tree = self.windows.get_mut(&w).unwrap();
        if !node.id.is_none() {
            if let Some(child) = tree.records.get_mut(&node.id) {
                // An annotation updates a cached description, not its draw/link
                // lifetime. In particular, Dock annotates cached panel bodies:
                // marking them drawn would discard their retained parent link,
                // or revive a body whose content list has already been replaced.
                if child.seen != self.frame && child.annotated != self.frame {
                    reuse_node(&mut child.next, &child.node);
                }
                child.annotated = self.frame;
                child.next.role = node.role;
                child.next.pos_in_set = node.pos_in_set;
                child.next.set_size = node.set_size;
                child.next.level = node.level;
                child.next.states.insert(node.states);
                child.next.actions.insert(node.actions);
                if node.table.is_some() { child.next.table = node.table; }
                if !node.name.is_empty() { child.next.name = node.name; }
            }
            return;
        }
        let mut owner = tree.records.get_mut(&f.id).unwrap();
        let id = if let Some(&id) = owner.parts.get(&key) {
            id
        } else {
            // Part IDs route across windows. Another record of this owner may have
            // allocated since our last draw, while the floor covers dropped records.
            let floor = self.windows.iter()
                .filter(|(window, _)| **window != w)
                .filter_map(|(_, other)| other.records.get(&f.id))
                .fold(self.part_floor, |highest, record| highest.max(record.next_part));
            tree = self.windows.get_mut(&w).unwrap();
            owner = tree.records.get_mut(&f.id).unwrap();
            let next = owner.next_part.max(floor).saturating_add(1);
            owner.next_part = next;
            let id = u16::try_from(next).map_or_else(|_| NodeId::widget(alloc()), |part| NodeId::part(f.id.uid(), part));
            owner.parts.insert(key, id);
            id
        };
        owner.drawn_parts.push(id);
        let parent = parent_key.and_then(|key| owner.parts.get(&key).copied()).unwrap_or(f.id);
        Self::touch(tree, id, parent, f.list, self.frame);
        node.id = id;
        let rec = tree.records.get_mut(&id).unwrap();
        debug_assert!(!rec.retired, "a retired part ID cannot be reused");
        rec.owner = f.id;
        rec.part_key = key;
        rec.looked_up = looked_up;
        rec.drawn = drawn;
        rec.next = node;
    }
    /// The path of the node being built could not be named yet: it is asked again once the
    /// frame has drawn (`set_path_resolver`), and after every later frame until it is named.
    pub fn path_unknown(&mut self, token: u32) {
        let f = self.stack[token as usize];
        if let Some(w) = f.window {
            if !self.paths_unknown.contains(&(w, f.id)) {
                self.paths_unknown.push((w, f.id));
                self.paths_added = true;
            }
        }
    }
    /// Whether the node being built still waits for its path (`path_unknown`): its widget names
    /// it again when it draws.
    pub fn path_pending(&self, token: u32) -> bool {
        if self.paths_unknown.is_empty() {
            return false;
        }
        let f = self.stack[token as usize];
        f.window.is_some_and(|w| self.paths_unknown.contains(&(w, f.id)))
    }
    pub fn is_current_node(&self, uid: u64) -> bool { self.stack.last().is_some_and(|f| f.id == NodeId::widget(uid)) }
    pub fn set_label_for(&mut self, token: u32, target: u64) {
        let f = self.stack[token as usize];
        if let Some(rec) = f.window.and_then(|w| self.windows.get_mut(&w)).and_then(|w| w.records.get_mut(&f.id)) { rec.label_for = NodeId::widget(target); }
    }
    pub fn action_owner(&self, id: NodeId) -> NodeId {
        self.windows.values().find_map(|tree| {
            tree.records.get(&id).filter(|r| !r.retired && !r.owner.is_none())
        }).map_or(id, |r| r.owner)
    }
    pub fn action_part_key(&self, id: NodeId) -> Option<u64> {
        self.windows.values().find_map(|tree| {
            tree.records.get(&id).filter(|r| !r.retired && !r.owner.is_none())
        }).map(|r| r.part_key)
    }
    pub fn close_window(&mut self, window: WindowId) {
        if let Some(tree) = self.windows.remove(&key(window)) {
            for record in tree.records.into_values() {
                self.part_floor = self.part_floor.max(record.next_part);
            }
        }
    }
    pub fn recycle_bytes(&mut self, window: WindowId, mut bytes: Vec<u8>) {
        if let Some(w) = self.windows.get_mut(&key(window)) {
            bytes.clear();
            w.bytes = bytes;
        }
    }
    pub fn record_action(&mut self, req: u64, result: ActionResult) {
        if let Some((id, value)) = self.pending.as_mut() {
            if *id == req && *value == ActionResult::Unhandled {
                *value = result;
            }
        }
    }
    pub fn announce(&mut self, text: &str, live: Live) {
        if self.on {
            self.announcements.push(Notification::Announce {
                text: text.into(),
                live,
            });
        }
    }
    pub fn node_window(&self, id: NodeId) -> Option<WindowId> {
        self.windows.iter().find_map(|(key, tree)| {
            tree.records.get(&id).filter(|r| r.emitted && !r.retired).map(|_| WindowId(key.0, key.1))
        })
    }

    pub fn node_area(
        &self,
        window: WindowId,
        id: NodeId,
    ) -> Option<(Area, makepad_a11y::Rect, States)> {
        let rec = self.windows.get(&key(window))?.records.get(&id)?;
        (rec.emitted && !rec.retired)
            .then_some((rec.area, rec.node.bounds, rec.node.states))
    }

    /// Update an action target from its widget when it redrew between semantic frames.
    pub fn refresh_node_area(&mut self, id: NodeId, area: Area) {
        if let Some(record) = self.windows.values_mut().find_map(|tree| tree.records.get_mut(&id)) {
            record.area = area;
        }
    }

    /// `list_redraw` excludes freed lists, including pool slots awaiting reuse. `bounds` runs
    /// after all turtles finish, also updating cached nodes when their view transform moves.
    /// `origin` is an area's unclipped top-left then, which a node's text follows.
    pub fn finish_frame(
        &mut self,
        focus: Area,
        mut list_redraw: impl FnMut(DrawListId) -> Option<u64>,
        mut bounds: impl FnMut(Area) -> Option<makepad_a11y::Rect>,
        mut origin: impl FnMut(Area) -> Option<[f32; 2]>,
        mut emit: impl FnMut(WindowId, Vec<u8>),
    ) {
        if !self.on {
            return;
        }
        let serving = !self.lookups.is_empty();
        let sticky = if serving { self.lookup_frame } else { self.sticky };
        for (window, tree) in &mut self.windows {
            tree.ids.clear();
            tree.ids.extend(tree.records.keys().copied());
            for rec in tree.records.values_mut() {
                rec.reachable = false;
                let redraw = rec.list.and_then(&mut list_redraw);
                rec.alive = !rec.retired && if rec.looked_up != 0 {
                    rec.looked_up == sticky
                } else {
                    rec.seen == self.frame || redraw.is_some_and(|r| r == rec.redraw)
                };
                if rec.seen != self.frame && rec.annotated != self.frame {
                    reuse_node(&mut rec.next, &rec.node);
                    // A name a tip gave is given again below, from the tip as it is now.
                    if rec.named_by_tip {
                        rec.next.name.clear();
                    }
                }
                rec.named_by_tip = false;
                if rec.alive {
                    if !rec.owner.is_none() {
                        // Parts carry their own bounds, but focus belongs to the owner's real
                        // Area; one drawn as an area of its own stands where that area shows.
                        if !rec.drawn.is_empty() && (rec.looked_up == 0 || rec.seen == self.frame) {
                            shown_at(&mut rec.next, bounds(rec.drawn));
                        } else if let (Some(at), Some(now)) = (rec.text_at, origin(rec.area)) {
                            let [dx, dy] = [now[0] - at[0], now[1] - at[1]];
                            if dx != 0.0 || dy != 0.0 {
                                rec.next.bounds.x += dx;
                                rec.next.bounds.y += dy;
                                follow_origin(&mut rec.next, [dx, dy]);
                                rec.text_at = Some(now);
                            }
                        }
                    } else {
                        if !rec.area.is_empty() {
                            shown_at(&mut rec.next, bounds(rec.area));
                        }
                        if let (Some(at), Some(now)) = (rec.text_at, origin(rec.area)) {
                            follow_origin(&mut rec.next, [now[0] - at[0], now[1] - at[1]]);
                            rec.text_at = Some(now);
                        }
                    }
                    if let Some(r) = redraw {
                        rec.redraw = r;
                    }
                    rec.next.relations.labelled_by.retain(|id| !rec.generated_labels.contains(id));
                    rec.generated_labels.clear();
                    rec.next.children.clear();
                    rec.next.states.remove(States::FOCUSED);
                }
            }
            // Repeated DrawStep entries append to drawn_children. Cached children follow them
            // in the previous order; a child reparented this frame belongs only to its new parent.
            for id in &tree.ids {
                let rec = tree.records.get_mut(id).unwrap();
                let mut old = std::mem::take(&mut rec.children);
                let mut drawn = std::mem::take(&mut rec.drawn_children);
                for child in &old {
                    if tree
                        .records
                        .get(child)
                        .is_some_and(|r| r.alive && r.parent == *id && r.seen != self.frame)
                    {
                        drawn.push(*child);
                    }
                }
                drawn.retain(|child| {
                    tree.records
                        .get(child)
                        .is_some_and(|r| r.alive && r.parent == *id)
                });
                old.clear();
                let rec = tree.records.get_mut(id).unwrap();
                rec.children = drawn;
                rec.drawn_children = old;
            }
            tree.walk.clear();
            tree.walk.push((tree.root, NodeId::NONE, 0));
            while let Some((id, parent, depth)) = tree.walk.pop() {
                let Some(rec) = tree
                    .records
                    .get_mut(&id)
                    .filter(|r| r.alive && !r.reachable)
                else {
                    continue;
                };
                rec.reachable = true;
                rec.semantic_parent = parent;
                rec.depth = depth;
                if rec.next.states.contains(States::HIDDEN) {
                    rec.reachable = false;
                    continue;
                }
                let emitted = emits(&rec.next);
                let next_parent = if emitted { id } else { parent };
                tree.walk.extend(
                    rec.children
                        .iter()
                        .rev()
                        .map(|c| (*c, next_parent, depth + 1)),
                );
                if emitted && !parent.is_none() {
                    if let Some(p) = tree.records.get_mut(&parent) {
                        p.next.children.push(id);
                    }
                }
            }
            // Resolve explicit label_for after all draws, including forward references. Labels
            // and fields have the same ids whether the consumer is an OS adapter or a remote tool.
            for id in &tree.ids {
                let Some(label) = tree.records.get(id).filter(|r| r.reachable && !r.label_for.is_none()) else { continue };
                let target = label.label_for;
                if let Some(field) = tree.records.get_mut(&target).filter(|r| r.reachable) {
                    if !field.next.relations.labelled_by.contains(id) { field.next.relations.labelled_by.push(*id); field.generated_labels.push(*id); }
                }
            }
            // A control with no name of its own inside a tip is named by the tip's text (a
            // tooltip is a name's last resort, as an HTML `title` is): what a pointer reads on
            // hover is what a screen reader hears, from one source.
            tree.tipped.clear();
            for id in &tree.ids {
                let Some(tip) = tree.records.get(id).filter(|r| r.reachable && r.next.role == Role::Tooltip && !r.next.description.is_empty()) else { continue };
                tree.tipped.extend(tip.next.children.iter().map(|child| (*child, *id)));
            }
            for &(child, tip) in &tree.tipped {
                if !tree.records.get(&child).is_some_and(|r| r.next.name.is_empty() && r.next.role.is_interactive()) {
                    continue;
                }
                let text = std::mem::take(&mut tree.records.get_mut(&tip).unwrap().next.description);
                let rec = tree.records.get_mut(&child).unwrap();
                set_string(&mut rec.next.name, &text);
                rec.named_by_tip = true;
                tree.records.get_mut(&tip).unwrap().next.description = text;
            }
            let next_focus = if tree.records.get(&self.requested_focus).is_some_and(|r| r.reachable && r.area == focus && emits(&r.next)) {
                self.requested_focus
            } else if focus.is_empty() {
                NodeId::NONE
            } else {
                // Several wrappers can alias a child's Area. Prefer the deepest emitted
                // owner; only consult a pruned wrapper's ancestor when no emitted owner matches.
                tree.records
                    .iter()
                    .filter(|(_, r)| r.reachable && r.area == focus && emits(&r.next) && (r.owner.is_none() || r.next.states.contains(States::SELECTED)))
                    .max_by_key(|(id, r)| (r.depth, std::cmp::Reverse(**id)))
                    .map(|(id, _)| *id)
                    .or_else(|| {
                        tree.records
                            .values()
                            .filter(|r| {
                                r.reachable && r.area == focus && !r.semantic_parent.is_none()
                            })
                            .max_by_key(|r| r.depth)
                            .map(|r| r.semantic_parent)
                    })
                    .unwrap_or(NodeId::NONE)
            };
            if let Some(rec) = tree.records.get_mut(&next_focus) {
                rec.next.states.insert(States::FOCUSED);
            }
            let update = &mut tree.update;
            update.full = tree.full;
            update.root = tree
                .records
                .get(&tree.root)
                .filter(|r| r.reachable && emits(&r.next))
                .map_or(NodeId::NONE, |_| tree.root);
            update.focus = next_focus;
            update.nodes.clear();
            update.removed.clear();
            update.notifications.clear();
            if tree.focus != next_focus {
                update
                    .notifications
                    .push(Notification::FocusChanged(next_focus));
            }
            for (id, rec) in &mut tree.records {
                let emitted = rec.reachable && emits(&rec.next);
                if emitted && (tree.full || !rec.emitted || rec.node != rec.next) {
                    if rec.emitted {
                        notifications(&rec.node, &rec.next, &mut update.notifications);
                    } else if rec.next.live != Live::Off
                        && (!rec.next.name.is_empty()
                            || !rec.next.value.is_empty()
                            || rec
                                .next
                                .text
                                .as_ref()
                                .is_some_and(|t| !t.content.is_empty()))
                    {
                        update
                            .notifications
                            .push(Notification::LiveRegionChanged(*id));
                    }
                    update.nodes.push(std::mem::take(&mut rec.next));
                } else if rec.emitted && !emitted {
                    update.removed.push(*id);
                }
                rec.emitted = emitted;
            }
            update
                .notifications
                .extend(self.announcements.iter().cloned());
            if tree.full
                || update.root != tree.sent_root
                || tree.focus != next_focus
                || !update.nodes.is_empty()
                || !update.removed.is_empty()
                || !update.notifications.is_empty()
            {
                makepad_a11y::wire::encode_update(update, &mut tree.bytes);
                emit(
                    WindowId(window.0, window.1),
                    std::mem::take(&mut tree.bytes),
                );
                tree.full = false;
                tree.sent_root = update.root;
            }
            for node in update.nodes.drain(..) {
                let id = node.id;
                tree.records.get_mut(&id).unwrap().next = node;
            }
            for rec in tree.records.values_mut() {
                std::mem::swap(&mut rec.node, &mut rec.next);
            }
            tree.records.retain(|_, rec| {
                if !rec.reachable {
                    self.part_floor = self.part_floor.max(rec.next_part);
                }
                rec.reachable
            });
            tree.focus = next_focus;
        }
        self.announcements.clear();
        self.lookup_done = std::mem::take(&mut self.snapshot);
        if serving {
            self.sticky = self.lookup_frame;
            for (source, _, _) in self.lookups.drain(..) {
                match source {
                    LookupSource::Native(seq) => self.lookup_done = self.lookup_done.max(seq),
                    LookupSource::Host(req) => self.host_lookups_done.push(req),
                }
            }
        }
        self.host_lookups_done.extend(std::mem::take(&mut self.host_snapshots));
    }
}
fn ancestor(tree: &WindowTree, candidate: NodeId, mut child: NodeId) -> bool {
    while !child.is_none() {
        if child == candidate {
            return true;
        }
        let Some(rec) = tree.records.get(&child) else {
            break;
        };
        child = rec.parent;
    }
    false
}

/// A node's text geometry moved with its area (a parent aligned it after its semantics ran).
fn follow_origin(node: &mut Node, [dx, dy]: [f32; 2]) {
    if dx == 0.0 && dy == 0.0 {
        return;
    }
    if let Some(text) = node.text.as_mut() {
        for line in &mut text.lines {
            line.rect.x += dx;
            line.rect.y += dy;
            line.baseline += dy;
        }
        for x in &mut text.glyph_x {
            *x += dx;
        }
    }
}

// Derived Node::clone_from would replace every String. Cached records copy into their
// spare buffers instead, so an unchanged active frame allocates nothing after warmup.
fn reuse_node(to: &mut Node, from: &Node) {
    to.id = from.id;
    to.role = from.role;
    to.states = from.states;
    to.actions = from.actions;
    to.bounds = from.bounds;
    to.range = from.range;
    to.toggle = from.toggle;
    to.level = from.level;
    to.pos_in_set = from.pos_in_set;
    to.set_size = from.set_size;
    to.live = from.live;
    to.table = from.table;
    for (to, from) in [
        (&mut to.name, &from.name),
        (&mut to.description, &from.description),
        (&mut to.value, &from.value),
        (&mut to.placeholder, &from.placeholder),
        (&mut to.key_shortcut, &from.key_shortcut),
        (&mut to.role_description, &from.role_description),
        (&mut to.class, &from.class),
        (&mut to.path, &from.path),
    ] {
        set_string(to, from);
    }
    for (tag, _) in makepad_a11y::Relations::NAMES {
        to.relations
            .get_mut(*tag)
            .unwrap()
            .clone_from(from.relations.get(*tag).unwrap());
    }
    to.custom_actions.clone_from(&from.custom_actions);
    match &from.text {
        Some(from) => {
            let to = to.text.get_or_insert_with(Default::default);
            set_string(&mut to.content, &from.content);
            to.selection = from.selection;
            to.lines.clone_from(&from.lines);
            to.glyph_x.clone_from(&from.glyph_x);
        }
        None => to.text = None,
    }
}

fn emits(n: &Node) -> bool {
    n.role != Role::Generic || !n.name.is_empty() || !n.actions.is_empty()
}
// A slow launch's first frames see a settled tree, a fast one's see it still change.
#[relax(keep_reachable)]
fn notifications(old: &Node, new: &Node, out: &mut Vec<Notification>) {
    let id = new.id;
    let name = old.name != new.name;
    let value = old.value != new.value || old.toggle != new.toggle || old.range != new.range;
    if name {
        out.push(Notification::NameChanged(id));
    }
    if value {
        out.push(Notification::ValueChanged(id));
    }
    if old.states != new.states {
        out.push(Notification::StatesChanged {
            node: id,
            old: old.states,
            new: new.states,
        });
    }
    if old.children != new.children {
        out.push(Notification::ChildrenChanged(id));
    }
    let a = old.text.as_ref().map_or("", |t| t.content.as_str());
    let b = new.text.as_ref().map_or("", |t| t.content.as_str());
    if a != b {
        let mut prefix = a.bytes().zip(b.bytes()).take_while(|(a, b)| a == b).count();
        while !a.is_char_boundary(prefix) || !b.is_char_boundary(prefix) {
            prefix -= 1;
        }
        let mut suffix = a[prefix..]
            .bytes()
            .rev()
            .zip(b[prefix..].bytes().rev())
            .take_while(|(a, b)| a == b)
            .count();
        while !a.is_char_boundary(a.len() - suffix) || !b.is_char_boundary(b.len() - suffix) {
            suffix -= 1;
        }
        out.push(Notification::TextChanged {
            node: id,
            start: prefix as u32,
            removed: (a.len() - prefix - suffix) as u32,
            inserted: (b.len() - prefix - suffix) as u32,
        });
    }
    if old.text.as_ref().map(|t| t.selection) != new.text.as_ref().map(|t| t.selection) {
        out.push(Notification::CaretMoved(id));
    }
    if new.live != Live::Off && (name || value || a != b) {
        out.push(Notification::LiveRegionChanged(id));
    }
}

/// Copy only when different, retaining the destination's allocation on changes too.
pub fn set_string(to: &mut String, value: &str) {
    if to != value {
        to.clear();
        to.push_str(value);
    }
}

impl Cx {
    pub fn a11y_announce(&mut self, text: &str, live: Live) {
        if self.a11y.on {
            self.a11y.announce(text, live);
            self.redraw_all();
        }
    }
    pub(crate) fn a11y_finish_frame(&mut self) {
        if !self.a11y.on {
            return;
        }
        if !self.a11y.paths_unknown.is_empty() {
            // Kept until named: the graph may read a widget made mid-draw only after a later
            // frame. A node whose window or record went is dropped.
            let mut unknown = std::mem::take(&mut self.a11y.paths_unknown);
            if let Some(resolve) = PATH_RESOLVER.get() {
                unknown.retain(|(w, id)| {
                    let Some(root) = self.a11y.windows.get(w).filter(|t| t.records.contains_key(id)).map(|t| t.root.uid()) else {
                        return false;
                    };
                    let Some(path) = resolve(self, id.uid(), root) else { return true };
                    if let Some(rec) = self.a11y.windows.get_mut(w).and_then(|t| t.records.get_mut(id)) {
                        rec.next.path = path;
                    }
                    false
                });
            } else {
                unknown.clear();
            }
            self.a11y.paths_unknown = unknown;
        }
        self.a11y.paths_settled = !std::mem::take(&mut self.a11y.paths_added);
        let mut a11y = std::mem::take(&mut self.a11y);
        let mut ops = std::mem::take(&mut self.platform_ops);
        a11y.finish_frame(
            self.keyboard.key_focus(),
            |id| {
                self.draw_lists
                    .checked_index(id)
                    .filter(|_| !self.draw_lists.is_id_freed(id))
                    .map(|l| l.redraw_id)
            },
            |area| snapshot_rect(&area, self).map(semantic_rect),
            |area| area.is_valid(self).then(|| {
                let pos = area.rect(self).pos;
                [pos.x as f32, pos.y as f32]
            }),
            |window, bytes| ops.push_back(CxOsOp::A11yUpdate { window, bytes }),
        );
        let seq = a11y.take_lookup_done();
        if seq != 0 {
            ops.push_back(CxOsOp::A11yLookupDone { seq });
        }
        for req in a11y.take_host_lookups_done() {
            ops.push_back(CxOsOp::A11yHostLookupDone { req });
        }
        if a11y.frame_covers {
            a11y.built = Some((self.event_id, self.keyboard.key_focus()));
        }
        if a11y.build_on_step {
            a11y.build_on_step = false;
            a11y.set_consumers(a11y.consumers);
        }
        self.platform_ops = ops;
        self.a11y = a11y;
    }
    /// A frame begins to draw (`redraw_all`: every list records again). It marks the tree built
    /// only if it covers the events before it: it collects every node again, or no event reached
    /// the app since the tree was last built. A frame that draws some lists keeps the others'
    /// nodes as they were, and an event may have changed what their widgets describe without a
    /// redraw (a pointer a view took on hover, drawing only the status bar): the tree is then
    /// not current, and the next snapshot draws every window. Under the virtual clock every frame
    /// covers its events: the app draws only on a `/step`, and a caller that wants a fresher tree
    /// steps a frame first ([`Self::a11y_lookup`]).
    pub(crate) fn a11y_begin_frame(&mut self, redraw_all: bool) {
        let covers = redraw_all || crate::remote::app_clock::enabled()
            || self.a11y.built == Some((self.event_id, self.keyboard.key_focus()));
        self.a11y.begin_frame();
        self.a11y.frame_covers = covers;
    }
    /// The tree the builder last built is still the app's ([`CxA11y::current`]): a snapshot of it
    /// needs no frame.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn a11y_tree_current(&self) -> bool {
        self.a11y.current(self.event_id, self.keyboard.key_focus(), self.need_redrawing())
    }
    /// The HAL's consumers changed (`consumers`, the app host's added): a builder that comes back
    /// on redraws every window to build its tree, unless the tree it built last is still the
    /// app's ([`Self::a11y_tree_current`]). A snapshot consumer (a remote or test request) holds
    /// the builder only while its request runs, so between requests that draw nothing, each one
    /// would otherwise draw every window again.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn a11y_consumers_changed(&mut self, consumers: u32) {
        if consumers != 0 && !self.a11y.on && self.a11y_tree_current() {
            self.a11y.resume(consumers);
            return;
        }
        if self.a11y.set_consumers(consumers) {
            self.a11y_redraw_for_request();
        }
    }
    /// A semantic lookup from the HAL (`seq`, `query`): a snapshot (an empty query) of a tree that
    /// is still the app's is acknowledged at once, with no frame; anything else is built and
    /// acknowledged by the next frame. Under the virtual clock the app draws only on a `/step`, so
    /// between two steps the tree its last frame built is what it shows: a snapshot is
    /// acknowledged at once over it too. Waiting for a frame there waited out each read's
    /// timeout while the caller that steps waited for the read (an app run's 5 fps pass: every
    /// layout read 5 s, its counter's clicks unseen, 11-19). The caller's hold ends with its
    /// read, before it steps, so under the virtual clock a lookup also keeps the builder on
    /// through the next frame that draws (`build_on_step`): that frame publishes what changed,
    /// and the next snapshot shows it. Without it no stepped frame built a tree while no read
    /// was running, and every later snapshot showed the first one's tree (11-26). The read asks
    /// for no frame of its own: a read never makes the app unsettled. After a partial frame the
    /// tree may keep a node a widget that did not redraw left behind; under the virtual clock
    /// that is accepted: a caller that wants a fresher tree steps a frame first.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn a11y_lookup(&mut self, seq: u32, query: &str) {
        self.a11y_lookup_with_clock(seq, query, crate::remote::app_clock::enabled());
    }
    #[cfg(not(target_arch = "wasm32"))]
    fn a11y_lookup_with_clock(&mut self, seq: u32, query: &str, virtual_clock: bool) {
        let shown = self.a11y_tree_current() || (virtual_clock && self.a11y.built.is_some());
        if seq != 0 && query.trim().is_empty() && self.a11y.on && shown {
            self.platform_ops.push_back(CxOsOp::A11yLookupDone { seq });
            self.a11y.build_on_step = virtual_clock;
            return;
        }
        if self.a11y.request_lookup(LookupSource::Native(seq), query) {
            self.a11y.build_on_step = virtual_clock;
            self.a11y_redraw_for_request();
        }
    }
    /// Redraws every window for a tree request. The frame is the request's alone
    /// ([`Self::a11y_answer_frame`]) when nothing else waits for one: no redraw, no next frame,
    /// none but this request's own asks.
    #[cfg(not(target_arch = "wasm32"))]
    fn a11y_redraw_for_request(&mut self) {
        let alone = self.a11y_answer_frame == Some(self.frame_requests)
            || !(self.need_redrawing() || self.has_pending_next_frames());
        self.redraw_all();
        self.a11y_answer_frame = alone.then_some(self.frame_requests);
    }
    /// The frame about to draw takes the request's claim: true when it is drawn only to answer a
    /// tree request, with no frame asked for by anything else since the request asked
    /// (its CPU is the request's, [`crate::remote::charge_answered`]).
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn a11y_take_answer_frame(&mut self) -> bool {
        self.a11y_answer_frame.take() == Some(self.frame_requests)
    }
}
/// A drawn node's bounds: its area clipped by every clip it drew under, on every side. None:
/// nothing of it is inside them (a row a list scrolled past an edge, a panel a scroll view
/// moved away), so it is offscreen, with no bounds.
fn shown_at(node: &mut Node, shown: Option<makepad_a11y::Rect>) {
    node.states.set(States::OFFSCREEN, shown.is_none());
    node.bounds = shown.unwrap_or_default();
}

pub fn semantic_rect(rect: crate::makepad_math::Rect) -> makepad_a11y::Rect {
    makepad_a11y::Rect {
        x: rect.pos.x as f32,
        y: rect.pos.y as f32,
        w: rect.size.x as f32,
        h: rect.size.y as f32,
    }
}

/// Clipped window-local bounds, using the same transform as widget snapshots.
pub fn snapshot_rect(area: &Area, cx: &Cx) -> Option<Rect> {
    if !area.is_valid(cx) {
        return None;
    }
    let rect = area.clipped_rect(cx);
    if rect.size.x <= 0.0 || rect.size.y <= 0.0 {
        return None;
    }
    let draw_list = &cx.draw_lists[area.draw_list_id()?];
    // This is the final uniform consumed by the shader. Parent transforms are
    // already assigned to children by set_view_transform, not composed here.
    let matrix = draw_list.draw_list_uniforms.view_transform;
    if matrix.v == Mat4f::identity().v {
        return Some(rect);
    }
    if !matrix.v.iter().all(|value| value.is_finite()) {
        return None;
    }
    // Preserve the existing reporting for 3D/perspective lists: projecting
    // those correctly also needs the pass camera and the widget's draw depth.
    if matrix.v[3] != 0.0
        || matrix.v[7] != 0.0
        || matrix.v[11] != 0.0
        || matrix.v[15] != 1.0
        || matrix.v[8] != 0.0
        || matrix.v[9] != 0.0
    {
        return Some(rect);
    }
    let mut min = dvec2(f64::INFINITY, f64::INFINITY);
    let mut max = dvec2(f64::NEG_INFINITY, f64::NEG_INFINITY);
    for corner in [
        rect.pos,
        rect.pos + dvec2(rect.size.x, 0.0),
        rect.pos + dvec2(0.0, rect.size.y),
        rect.pos + rect.size,
    ] {
        let point = dvec2(
            corner.x * matrix.v[0] as f64 + corner.y * matrix.v[4] as f64 + matrix.v[12] as f64,
            corner.x * matrix.v[1] as f64 + corner.y * matrix.v[5] as f64 + matrix.v[13] as f64,
        );
        if !point.x.is_finite() || !point.y.is_finite() {
            return None;
        }
        min.x = min.x.min(point.x);
        min.y = min.y.min(point.y);
        max.x = max.x.max(point.x);
        max.y = max.y.max(point.y);
    }
    let rect = Rect {
        pos: min,
        size: max - min,
    };
    (rect.size.x > 0.0 && rect.size.y > 0.0).then_some(rect)
}

impl Cx {
    /// An unhandled activation can click a widget at its published bounds. Parts never get a
    /// synthetic click because another item may have moved into those bounds since publication.
    pub fn dispatch_a11y_action(&mut self, window: WindowId, request: ActionRequest) {
        use crate::{
            event::Event,
            studio::{RemoteMouseDown, RemoteMouseUp, StudioToApp},
        };
        #[cfg(not(target_arch = "wasm32"))]
        let already_refused = self.remote_activity.refusal.borrow().is_some();
        let target = self.a11y.node_area(window, request.node);
        let result = match target {
            None => ActionResult::NoSuchNode,
            Some((_, _, states)) if states.intersects(States::DISABLED | States::HIDDEN) => {
                ActionResult::Disabled
            }
            Some((area, bounds, _)) => {
                // The owner can retire this part while handling the action.
                let is_part = self.a11y.action_part_key(request.node).is_some();
                if request.action == Actions::FOCUS { self.a11y.requested_focus = request.node; }
                self.a11y.pending = Some((request.req, ActionResult::Unhandled));
                self.call_event_handler(&Event::A11yAction(request.clone()));
                let area = self.a11y.node_area(window, request.node).map_or(area, |(a, _, _)| a);
                let handled = self
                    .a11y
                    .pending
                    .take()
                    .map_or(ActionResult::Unhandled, |(_, r)| r);
                if handled != ActionResult::Unhandled {
                    // Shader-only animations can update pixels without recording widgets.
                    // Record the target's list once so its semantic state changes as well.
                    if matches!(handled, ActionResult::Handled | ActionResult::Fallback) {
                        self.redraw_area(area);
                    }
                    handled
                } else if request.action == Actions::FOCUS {
                    if area.is_valid(self) {
                        self.a11y.requested_focus = request.node;
                        self.set_key_focus_from_user(area);
                        self.inner_key_focus_change();
                        self.redraw_all();
                        ActionResult::Fallback
                    } else {
                        ActionResult::Unsupported
                    }
                } else if matches!(
                    request.action,
                    Actions::PRESS | Actions::TOGGLE | Actions::SELECT
                ) && !is_part && !bounds.is_empty()
                {
                    // The bounds are layout points; the studio pointer path remaps native points
                    // into layout (a window's DPI override), so hand it native points.
                    let (x, y) = bounds.center();
                    let center = dvec2(x as f64, y as f64);
                    let native = if self.windows.is_valid(window) { self.windows[window].layout_vec2d_to_native_points(center) } else { center };
                    let (x, y) = (native.x, native.y);
                    let time = self.seconds_since_app_start();
                    self.dispatch_studio_msg(
                        StudioToApp::MouseDown(RemoteMouseDown {
                            time,
                            x,
                            y,
                            button_raw_bits: 1,
                            modifiers: Default::default(),
                        }),
                        window,
                        dvec2(0.0, 0.0),
                    );
                    self.dispatch_studio_msg(
                        StudioToApp::MouseUp(RemoteMouseUp {
                            time: time + 0.001,
                            x,
                            y,
                            button_raw_bits: 1,
                            modifiers: Default::default(),
                        }),
                        window,
                        dvec2(0.0, 0.0),
                    );
                    ActionResult::Fallback
                } else {
                    ActionResult::Unsupported
                }
            }
        };
        self.platform_ops.push_back(CxOsOp::A11yActionDone {
            req: request.req,
            result: result as u8,
            #[cfg(not(target_arch = "wasm32"))]
            refused: if already_refused { None } else { self.remote_activity.refusal.borrow().clone() },
            #[cfg(target_arch = "wasm32")]
            refused: None,
        });
    }

    /// `ui type`'s fallback for a focused widget without REPLACE_TEXT. Preserve the
    /// normal text-input handler while marking this input as injected.
    pub(crate) fn a11y_type_fallback(&mut self, text: String) {
        #[cfg(not(target_arch = "wasm32"))]
        let _origin = crate::remote::remote_input_scope(self);
        self.call_event_handler(&crate::event::Event::TextInput(crate::event::TextInputEvent {
            input: text,
            ..Default::default()
        }));
    }

    /// Reports the outcome of a hosted typing request after its text handler returns.
    pub(crate) fn a11y_type_hosted(&mut self, req: u64, text: String) {
        // Keep the injection scope alive until we have read the handler's refusal.
        #[cfg(not(target_arch = "wasm32"))]
        let _origin = crate::remote::remote_input_scope(self);
        #[cfg(not(target_arch = "wasm32"))]
        let already_refused = self.remote_activity.refusal.borrow().is_some();
        self.a11y_type_fallback(text);
        self.platform_ops.push_back(CxOsOp::A11yTypeDone {
            req,
            #[cfg(not(target_arch = "wasm32"))]
            refused: if already_refused { None } else { self.remote_activity.refusal.borrow().clone() },
            #[cfg(target_arch = "wasm32")]
            refused: None,
        });
    }
}

#[cfg(test)]
#[path = "a11y_tests.rs"]
mod tests;

#[cfg(all(test, not(target_arch = "wasm32")))]
mod allocation_tests {
    use super::*;
    use crate::test_alloc::measured;

    #[test]
    fn off_snapshots_preserve_ids_and_os_continuity() {
        use makepad_a11y::consumer::{OS, REMOTE};
        let mut builder = CxA11y::default();
        let mut pool = crate::draw_list::CxDrawListPool::default();
        let list = pool.alloc();
        let part_key = 7;
        let draw = |builder: &mut CxA11y, name: &str| {
            builder.begin_frame();
            let root = builder.begin_node(1, None);
            builder.begin_window(WindowId(0, 1));
            builder.window_draw_list(list.id());
            let owner = builder.begin_node(2, Some(list.id()));
            builder.set_part(owner, part_key, None, Node {
                role: Role::Button, name: name.into(), ..Default::default()
            }, Area::Empty, || unreachable!("the part has a packed id"));
            builder.end_node(owner, Node { role: Role::Group, name: "Owner".into(), ..Default::default() }, Area::Empty);
            builder.end_window();
            builder.end_node(root, Node { role: Role::Window, name: "Test".into(), ..Default::default() }, Area::Empty);
            let mut updates = Vec::new();
            builder.finish_frame(
                Area::Empty, |_| Some(1), |_| None, |_| None,
                |_, bytes| updates.push(makepad_a11y::wire::decode_update(&bytes).expect("valid frame update")),
            );
            updates
        };

        assert!(builder.set_consumers(REMOTE), "the first snapshot activates building");
        let first = draw(&mut builder, "Item");
        assert_eq!(first.len(), 1, "the setup publishes one window");
        let part = first[0].nodes.iter().find(|n| n.name == "Item").expect("the setup publishes its part").id;
        let frame = builder.frame;
        let stack_capacity = builder.stack.capacity();
        builder.set_consumers(0);
        assert!(!builder.on && builder.consumers() == 0, "releasing the last consumer stops building");
        assert_eq!(builder.stack.capacity(), stack_capacity, "turning off retains scratch allocation");
        let off = measured(|| {
            for _ in 0..100_000 {
                if std::hint::black_box(builder.on) {
                    builder.begin_frame();
                }
                builder.finish_frame(
                    Area::Empty,
                    |_| unreachable!("off never inspects draw lists"),
                    |_| unreachable!("off never resolves bounds"),
                    |_| unreachable!("off never resolves origins"),
                    |_, _| unreachable!("off never emits a tree update"),
                );
            }
        });
        assert_eq!(off, 0, "100000 off frames allocate nothing after a populated snapshot");
        assert_eq!(builder.frame, frame, "off frames do not advance the builder frame");
        assert_eq!(builder.action_owner(part), NodeId::widget(2), "off preserves the part's action owner");
        assert_eq!(builder.action_part_key(part), Some(part_key), "off preserves the part's stable key");
        assert!(!builder.request_lookup(LookupSource::Native(9), ""), "off rejects snapshot requests");

        assert!(builder.set_consumers(REMOTE), "reactivation requests a full redraw");
        assert!(builder.request_lookup(LookupSource::Native(10), ""), "an empty query requests a snapshot frame");
        assert!(builder.request_lookup(LookupSource::Native(8), " \t"), "whitespace also requests a snapshot frame");
        assert!(builder.lookups.is_empty(), "snapshot requests build no lookup query");
        let next = draw(&mut builder, "Item");
        assert_eq!(next.len(), 1, "reactivation publishes the retained window");
        assert!(next[0].full, "the reactivation update is full");
        assert_eq!(builder.windows[&key(WindowId(0, 1))].records[&NodeId::widget(2)].parts[&part_key], part, "the retained key maps to the same part id");
        assert!(next[0].nodes.iter().any(|n| n.id == part && n.name == "Item"), "the rebuilt snapshot publishes the same part id");
        assert_eq!(builder.take_lookup_done(), 10, "the built frame acknowledges the greatest snapshot sequence");

        assert!(!builder.set_consumers(OS | REMOTE), "adding OS to a live snapshot does not reactivate");
        assert!(!builder.set_consumers(OS), "releasing REMOTE leaves OS continuous");
        assert!(builder.on, "OS keeps building between snapshot requests");
        assert!(draw(&mut builder, "Item").is_empty(), "an unchanged OS frame emits nothing");
        let changed = draw(&mut builder, "Changed");
        assert_eq!(changed.len(), 1, "a changed OS frame emits one update");
        assert!(!changed[0].full, "continuous OS updates remain incremental");
        assert_eq!(changed[0].nodes.len(), 1, "the OS update contains only the changed node");
        assert_eq!(changed[0].nodes[0].id, part, "the incremental update identifies the changed part");
        assert_eq!(changed[0].nodes[0].name, "Changed", "the incremental update carries the new node value");
    }

    #[test]
    fn off_and_unchanged_active_frames_allocate_nothing() {
        let mut builder = CxA11y::default();
        let off = measured(|| {
            for _ in 0..100_000 {
                if std::hint::black_box(builder.on) {
                    builder.begin_frame();
                }
                builder.finish_frame(
                    Area::Empty,
                    |_| unreachable!(),
                    |_| unreachable!(),
                    |_| unreachable!(),
                    |_, _| unreachable!(),
                );
            }
        });
        assert_eq!(off, 0);
        builder.set_consumers(makepad_a11y::consumer::TEST);
        let mut pool = crate::draw_list::CxDrawListPool::default();
        let list = pool.alloc();
        let frame = |builder: &mut CxA11y| {
            builder.begin_frame();
            let outer = builder.begin_node(9, None);
            let token = builder.begin_node(1, None);
            builder.begin_window(WindowId(0, 1));
            builder.window_draw_list(list.id());
            let child = builder.begin_node(2, Some(list.id()));
            let mut node = builder.take_node(child);
            node.role = Role::Button;
            set_string(&mut node.name, "Save");
            builder.end_node(child, node, Area::Empty);
            // an icon button its tip names
            let tip = builder.begin_node(3, Some(list.id()));
            let icon = builder.begin_node(4, Some(list.id()));
            let mut node = builder.take_node(icon);
            node.role = Role::Button;
            builder.end_node(icon, node, Area::Empty);
            let mut node = builder.take_node(tip);
            node.role = Role::Tooltip;
            set_string(&mut node.description, "Fit the whole map");
            builder.end_node(tip, node, Area::Empty);
            let mut node = builder.take_node(token);
            node.role = Role::Window;
            set_string(&mut node.name, "Test");
            builder.end_window();
            builder.end_node(token, node, Area::Empty);
            builder.end_node(outer, Node::default(), Area::Empty);
            let mut payload = None;
            builder.finish_frame(
                Area::Empty,
                |_| Some(1),
                |_| None,
                |_| None,
                |w, bytes| payload = Some((w, bytes)),
            );
            if let Some((w, bytes)) = payload {
                builder.recycle_bytes(w, bytes);
            }
        };
        for _ in 0..4 {
            frame(&mut builder);
        }
        let active = measured(|| {
            for _ in 0..1_000 {
                frame(&mut builder);
            }
        });
        assert_eq!(active, 0);
        let cached = measured(|| {
            for _ in 0..1_000 {
                builder.begin_frame();
                builder.finish_frame(Area::Empty, |_| Some(1), |_| None, |_| None, |_, _| unreachable!());
            }
        });
        assert_eq!(cached, 0);
        eprintln!(
            "a11y allocation probe: off=0/100000 frames; active unchanged=0/1000; cached=0/1000"
        );
    }
}
