use {
    crate::makepad_draw::{cx_2d::Cx2d, cx_3d::Cx3d, *},
    crate::widget::{WidgetRef, WidgetRegistry, WidgetUid, WidgetWeakRef},
    crate::widget_async::{current_splash_vm_id, update_global_ui_handle, MAIN_SPLASH_VM_ID},
    crate::window::Window,
    std::cell::RefCell,
    std::collections::{HashMap, HashSet},
    std::fs::OpenOptions,
    std::io::Write,
    std::path::PathBuf,
};
use crate::widget_hooks::WidgetHooks;

// WidgetTree contains weak widget refs (Rc/Weak-based) and RefCell,
// but we only ever access the tree from the main thread.
// The OnceLock for the empty static tree requires Sync.
unsafe impl Send for WidgetTree {}
unsafe impl Sync for WidgetTree {}

const NONE: u32 = u32::MAX;
/// Placeholder roots don't get swept until there are at least this many, so a few cost nothing.
const MIN_PLACEHOLDER_ROOTS_TO_SWEEP: usize = 64;

/// Cheap always-on counters for the path lookup hot path. Three integer
/// adds; no hashing, no allocation. They exist because "does this lookup
/// walk the tree?" is the difference between a hash probe and a thousand
/// node visits, and that is not observable any other way.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WidgetTreeStats {
    /// Path lookups served (hit or miss).
    pub lookups: u64,
    /// Lookups that could not be answered from the path cache.
    pub cache_misses: u64,
    /// Graph nodes visited by tree walks.
    pub walk_nodes: u64,
    /// Path-cache invalidations (anything that could turn a miss into a hit).
    pub invalidations: u64,
    /// Walks whose result could not be cached because the walk itself
    /// changed the graph underneath it.
    pub stores_skipped: u64,
}

fn allow_duplicate_sibling_names(name: LiveId) -> bool {
    name == LiveId(0)
}

pub fn live_id_token(id: LiveId) -> String {
    if id == LiveId(0) {
        return "-".to_string();
    }
    id.as_string(|name| {
        if let Some(name) = name {
            name.to_string()
        } else {
            format!("{:x}", id.0)
        }
    })
}

pub fn widget_type_names(cx: &Cx) -> HashMap<ScriptTypeId, LiveId> {
    let mut widget_type_names = HashMap::new();
    let widget_registry = cx.components.get::<WidgetRegistry>();
    for (type_id, (info, _)) in widget_registry.map.iter() {
        widget_type_names.insert(*type_id, info.name);
    }
    widget_type_names
}

/// The screen rect a viewer actually sees for `area`, or `None` when the area
/// is stale or clipped away entirely.
///
/// Always the *clipped* rect. `Area::rect` is unclipped, and a widget can be
/// drawn well outside its container's clip: a `PortalList` deliberately draws
/// recycled rows past both viewport edges (at least one every frame, more
/// after a scroll) and relies on the clip to hide them, and every scroll view
/// does the same at its margins. Reporting those unclipped rects makes the
/// tree describe rows at coordinates where they are invisible and where a
/// *different*, genuinely visible widget is drawn — so anything that turns a
/// reported rect into a click (the `--remote` `/snap` + `/click` loop, a
/// `makepad_test` locator, an accessibility reader) aims at the wrong widget.
/// Event hit-testing uses `Area::clipped_rect`; the tree must agree with it.
#[cfg(test)]
fn widget_screen_rect(area: &Area, cx: &Cx) -> Option<Rect> {
    if !area.is_valid(cx) {
        return None;
    }
    let rect = area.clipped_rect(cx);
    if rect.size.x <= 0.0 || rect.size.y <= 0.0 {
        return None;
    }
    Some(rect)
}

/// Snapshot coordinates follow the rendered 2D draw-list transform. Areas
/// intentionally retain local coordinates for canvas hosts' inverse-mapped
/// input, so this conversion must not change `Area` or ordinary hit-testing.
#[cfg(test)]
use makepad_platform::a11y::snapshot_rect as widget_snapshot_rect;

// ============================================================================
// WidgetTree: persistent graph + dense query index
// ============================================================================

pub struct WidgetTree {
    inner: RefCell<WidgetTreeInner>,
}

#[derive(Default)]
struct WidgetTreeInner {
    // Hot path (dense query index)
    names: Vec<LiveId>,
    subtree_end: Vec<u32>,
    scope: Vec<bool>,
    nodes: Vec<WidgetTreeNode>,
    uid_map: FastHashMap<WidgetUid, u32>,

    root_uid: WidgetUid,

    // Persistent graph, lazily synced from WidgetNode::children()
    graph: FastHashMap<WidgetUid, GraphNode>,
    // Per-entrypoint path cache keyed by xor-combined path hash.
    path_cache: FastHashMap<WidgetUid, FastHashMap<u64, Vec<PathCacheEntry>>>,
    /// Bumped by every invalidation that could turn a cached MISS into a
    /// hit (a node appearing, being renamed, re-parented, becoming
    /// searchable). A walk snapshots it and only writes its result back if
    /// nothing invalidated underneath it — otherwise the walk's own graph
    /// discoveries could persist a stale "not found" forever.
    path_cache_epoch: u64,
    stats: WidgetTreeStats,
    lookup_clashes: Option<Box<LookupClashCheck>>,
    dirty: FastHashSet<WidgetUid>,
    discovery_buffers: Vec<Vec<(LiveId, WidgetRef)>>,
    #[cfg(test)]
    flush_visits: usize,
    refresh_pending: Vec<WidgetUid>,
    refresh_retry: Vec<WidgetUid>,
    // Only set when tree topology changes (nodes added/removed, parent changes).
    // Property-only changes (name, widget ref, scope) are patched in-place.
    structure_dirty: bool,
    /// A LOOKUP found a topology change. Lookups settle stale nodes on their
    /// way through the graph and must not schedule a dense rebuild for it (a
    /// recycling list would make every frame pay one), so they leave
    /// `structure_dirty` alone. But they also consume the dirty mark, and with
    /// it the only thing that told `sync_dirty` the dense arrays are behind:
    /// children a lookup discovered first (a view's `on_render` output, for
    /// one) then never reached the dump, the snapshot or the flood searches.
    /// This remembers it, and only those dense readers act on it.
    dense_stale: bool,
    /// Graph nodes by name (unnamed ones aside): a path lookup the cache cannot answer checks
    /// the nodes with the path's last name instead of walking the root's whole subtree
    /// (collect_within_indexed). Holds every node of the graph under its current name; may
    /// also hold renamed or removed ones, which the lookup filters out.
    by_name: FastHashMap<LiveId, Vec<WidgetUid>>,
    /// Placeholder nodes that list children they never adopted (refresh's keep_real_parent):
    /// a walk through one reaches nodes whose parent chain does not lead through it, so the
    /// index answers no lookup whose subtree holds one.
    foreign_listers: FastHashSet<WidgetUid>,
    /// Parentless placeholders, tracked so `note_placeholder_root()` can sweep out the dead ones.
    ///
    /// They're made when a lookup starts at a widget nothing reports as a child (like one made from
    /// a template) or a child gets inserted under one. Nothing else notices when their widgets die.
    placeholder_roots: Vec<WidgetUid>,
    /// How many placeholder roots the last sweep kept. The next sweep waits for twice as many.
    placeholder_roots_kept: usize,
    /// Off-tree roots. Membership flags a parentless node as private and bounds the weak-ref sweep.
    confined_roots: FastHashSet<WidgetUid>,
    /// Uids bound to a live isolate's `ui`, including hosted Splashes. An unqualified global
    /// name search may cross ordinary search scopes, but cannot enter another VM's body.
    isolate_roots: FastHashSet<WidgetUid>,
    /// Children that a widget stopped reporting while something in them was alive (like a pooled row),
    /// keyed by that widget's uid.
    ///
    /// They get removed once nothing in them is alive, or along with their parent. Most apps never
    /// have any, so these live apart from the graph's nodes and only get looked at if there are some.
    detached: FastHashMap<WidgetUid, Vec<WidgetUid>>,
}

#[derive(Default)]
struct LookupClashCheck {
    file: Option<PathBuf>,
    seen: HashSet<(Vec<LiveId>, Vec<WidgetUid>)>,
    lines: Vec<String>,
}

struct WidgetTreeNode {
    uid: WidgetUid,
    widget: WidgetWeakRef,
    parent: u32,
}

struct GraphNode {
    name: LiveId,
    widget: WidgetWeakRef,
    placeholder: bool,
    scope: bool,
    parent: Option<WidgetUid>,
    children: Vec<WidgetUid>,
    /// `Cx::nesting_depth` at this widget's last draw while the exploded view
    /// was up — the plane it renders on. 0 = never stamped.
    nesting_depth: u32,
    /// Inserted via `insert_child`/`insert_child_deep` but not (yet) reported
    /// by the parent's `children()`. A refresh keeps such a child linked
    /// instead of unlinking and eventually removing its whole subtree, since
    /// hosts like Dock-style containers own these children outside the
    /// widget's child vec. Cleared the moment the parent reports it.
    manual: bool,
}

#[derive(Clone)]
struct PathCacheEntry {
    path: Vec<LiveId>,
    matches: Vec<PathCacheMatch>,
    /// Scope nodes the path enters, in walk order. The entry depends only on the structure
    /// outside scopes (which invalidates this root's cache); what lies inside a scope is
    /// asked of the scope's own cache at lookup time.
    scopes: Vec<ScopeHit>,
}

/// A scope node the path names as segment `rest - 1`: `path[rest..]` is searched inside it.
/// `after` is how many direct matches precede it in the walk's order.
#[derive(Clone, Copy)]
struct ScopeHit {
    after: usize,
    uid: WidgetUid,
    rest: usize,
}

#[derive(Clone)]
struct PathCacheMatch {
    uid: WidgetUid,
    widget: WidgetWeakRef,
}

impl Default for WidgetTree {
    fn default() -> Self {
        Self {
            inner: RefCell::new(WidgetTreeInner::default()),
        }
    }
}

/// One step of the iterative graph walk the finders share.
#[derive(Clone, Copy)]
struct WalkFrame {
    uid: WidgetUid,
    next_child_idx: usize,
    is_root: bool,
}

impl WidgetTree {
    // Patch a property in-place in the dense index (no structural rebuild needed).
    fn patch_name(inner: &mut WidgetTreeInner, uid: WidgetUid, name: LiveId) {
        if let Some(&idx) = inner.uid_map.get(&uid) {
            inner.names[idx as usize] = name;
        }
    }

    fn patch_widget(inner: &mut WidgetTreeInner, uid: WidgetUid, widget: &WidgetRef) {
        if let Some(&idx) = inner.uid_map.get(&uid) {
            inner.nodes[idx as usize].widget = widget.downgrade();
        }
    }

    fn patch_scope(inner: &mut WidgetTreeInner, uid: WidgetUid, scope: bool) {
        if let Some(&idx) = inner.uid_map.get(&uid) {
            inner.scope[idx as usize] = scope;
        }
    }

    fn path_hash(path: &[LiveId]) -> u64 {
        let mut hash = 0u64;
        for segment in path {
            hash ^= segment.0;
        }
        hash
    }

    fn cached_path_matches(
        inner: &WidgetTreeInner,
        root_uid: WidgetUid,
        path: &[LiveId],
    ) -> Option<(Vec<PathCacheMatch>, Vec<ScopeHit>)> {
        let hash = Self::path_hash(path);
        inner
            .path_cache
            .get(&root_uid)
            .and_then(|root_cache| root_cache.get(&hash))
            .and_then(|bucket| {
                bucket
                    .iter()
                    .find(|entry| entry.path.as_slice() == path)
                    .map(|entry| (entry.matches.clone(), entry.scopes.clone()))
            })
    }

    /// The cached answer for `path` as live widgets, read in place without
    /// cloning the cache entry. `None` when there is no entry or some matched
    /// widget is gone (the caller then takes the stale-repair path).
    fn cached_live_widgets(
        inner: &WidgetTreeInner,
        root_uid: WidgetUid,
        path: &[LiveId],
    ) -> Option<(Vec<WidgetRef>, Vec<ScopeHit>)> {
        let hash = Self::path_hash(path);
        let entry = inner
            .path_cache
            .get(&root_uid)
            .and_then(|root_cache| root_cache.get(&hash))
            .and_then(|bucket| bucket.iter().find(|entry| entry.path.as_slice() == path))?;
        let mut widgets = Vec::with_capacity(entry.matches.len());
        for cached in &entry.matches {
            widgets.push(cached.widget.upgrade()?);
        }
        Some((widgets, entry.scopes.clone()))
    }

    /// Read the first answer without materializing all matches or copying scope lists.
    /// Validate later matches too, so stale entries still take the repair path.
    fn cached_first_widget(
        inner: &WidgetTreeInner,
        root_uid: WidgetUid,
        path: &[LiveId],
    ) -> Option<(Option<WidgetRef>, u64)> {
        if path.is_empty() || root_uid == WidgetUid(0) {
            return Some((None, 0));
        }
        let Some(node) = inner.graph.get(&root_uid) else {
            return Some((None, 0));
        };
        if inner.dirty.contains(&root_uid)
            || (!node.placeholder && node.widget.upgrade().is_none())
        {
            return None;
        }
        let entry = inner.path_cache.get(&root_uid)?
            .get(&Self::path_hash(path))?
            .iter().find(|entry| entry.path.as_slice() == path)?;
        let mut direct = None;
        for (index, cached) in entry.matches.iter().enumerate() {
            let widget = cached.widget.upgrade()?;
            if index == 0 {
                direct = Some(widget);
            }
        }
        let mut first = None;
        let mut lookups = 1;
        for hit in &entry.scopes {
            let (widget, count) = Self::cached_first_widget(inner, hit.uid, &path[hit.rest..])?;
            lookups += count;
            if first.is_none() && hit.after == 0 {
                first = widget;
            }
        }
        if first.is_none() {
            first = direct;
        }
        Some((first, lookups))
    }

    fn store_path_matches(
        inner: &mut WidgetTreeInner,
        root_uid: WidgetUid,
        path: &[LiveId],
        matches: Vec<PathCacheMatch>,
        scopes: Vec<ScopeHit>,
    ) {
        // An EMPTY match list is stored, not dropped: "this path is not in
        // this subtree" is the answer a UI asks for most often (every
        // per-frame sync probing a control that lives on another page), and
        // re-deriving it means walking the entire widget tree. Every
        // mutation that could turn the answer into a hit invalidates the
        // entry (`invalidate_path_cache*`, guarded by `path_cache_epoch`).
        let hash = Self::path_hash(path);
        let root_cache = inner.path_cache.entry(root_uid).or_default();
        let bucket = root_cache.entry(hash).or_default();
        if let Some(entry) = bucket
            .iter_mut()
            .find(|entry| entry.path.as_slice() == path)
        {
            entry.matches = matches;
            entry.scopes = scopes;
            return;
        }
        bucket.push(PathCacheEntry {
            path: path.to_vec(),
            matches,
            scopes,
        });
    }

    fn invalidate_path_cache(inner: &mut WidgetTreeInner, uid: WidgetUid) {
        if uid != WidgetUid(0) {
            inner.stats.invalidations += 1;
            inner.path_cache_epoch = inner.path_cache_epoch.wrapping_add(1);
            inner.path_cache.remove(&uid);
        }
    }

    /// A change AT `start_uid`: created, removed, renamed, reparented, or its
    /// skip flag flipped. Ancestors' cached lookups may mention the node, so
    /// their maps are dropped — but only up to and including the first
    /// skip-search ANCESTOR: the cached walk prunes at such a node (it can
    /// match the node itself, never its descendants — see
    /// `collect_within_graph_with_skip`), so entries rooted above that
    /// barrier cannot mention `start_uid` and stay exact. The barrier node's
    /// own map is still dropped (a lookup rooted AT it does descend: the
    /// root frame ignores the flag), then the climb stops. `start_uid`'s own
    /// flag is deliberately NOT a barrier — its rename or removal is exactly
    /// what the ancestors below the barrier can still see.
    fn invalidate_path_cache_upward(inner: &mut WidgetTreeInner, start_uid: WidgetUid) {
        if start_uid == WidgetUid(0) {
            return;
        }
        inner.stats.invalidations += 1;
        inner.path_cache_epoch = inner.path_cache_epoch.wrapping_add(1);
        inner.path_cache.remove(&start_uid);
        let mut visited = HashSet::new();
        visited.insert(start_uid);
        let parent = inner.graph.get(&start_uid).and_then(|node| node.parent);
        Self::invalidate_ancestor_chain(inner, parent, &mut visited);
    }

    /// The CHILD SET of `parent_uid` changed — rows recycled in or out, the
    /// child vector reordered, an edge dropped — with no change to the
    /// parent node itself. Same barrier climb as
    /// `invalidate_path_cache_upward`, except the parent acts as its own
    /// barrier: a skip-search list's rows are invisible to every search
    /// rooted above the list, so their churn ends here. This is what keeps a
    /// scrolling PortalList from wiping the app-level cache every frame.
    fn invalidate_path_cache_from_child_change(
        inner: &mut WidgetTreeInner,
        parent_uid: WidgetUid,
    ) {
        if parent_uid == WidgetUid(0) {
            return;
        }
        inner.stats.invalidations += 1;
        inner.path_cache_epoch = inner.path_cache_epoch.wrapping_add(1);
        inner.path_cache.remove(&parent_uid);
        let next = match inner.graph.get(&parent_uid) {
            Some(node) if !node.scope => node.parent,
            _ => None,
        };
        let mut visited = HashSet::new();
        visited.insert(parent_uid);
        Self::invalidate_ancestor_chain(inner, next, &mut visited);
    }

    /// Drop cache maps up an ancestor chain, stopping after the first
    /// skip-search node (its own map dropped, nothing above touched).
    fn invalidate_ancestor_chain(
        inner: &mut WidgetTreeInner,
        mut current: Option<WidgetUid>,
        visited: &mut HashSet<WidgetUid>,
    ) {
        while let Some(uid) = current {
            if uid == WidgetUid(0) || !visited.insert(uid) {
                break;
            }
            inner.path_cache.remove(&uid);
            let Some(node) = inner.graph.get(&uid) else {
                break;
            };
            if node.scope {
                break;
            }
            current = node.parent;
        }
    }

    pub fn observe_node(
        &self,
        uid: WidgetUid,
        name: LiveId,
        widget: WidgetRef,
        parent: Option<WidgetUid>,
    ) {
        if uid == WidgetUid(0) || widget.is_empty() {
            return;
        }

        let scope = widget.search_scope();
        let mut inner = self.inner.borrow_mut();

        let mut old_parent = None;
        let mut node_is_new = false;
        let mut widget_changed = false;
        let mut name_changed = false;
        let mut scope_changed = false;
        let mut parent_changed = false;

        match inner.graph.get_mut(&uid) {
            Some(node) => {
                old_parent = node.parent;
                if node.name != name {
                    node.name = name;
                    name_changed = true;
                }
                if node.placeholder || node.widget != widget {
                    node.widget = widget.downgrade();
                    node.placeholder = false;
                    widget_changed = true;
                }
                if node.scope != scope {
                    node.scope = scope;
                    scope_changed = true;
                }
                if node.parent != parent {
                    node.parent = parent;
                    parent_changed = true;
                }
            }
            None => {
                inner.graph.insert(
                    uid,
                    GraphNode {
                        name,
                        widget: widget.downgrade(),
                        placeholder: false,
                        scope,
                        parent,
                        children: Vec::new(),
                    nesting_depth: 0,
                    manual: false,
                    },
                );
                node_is_new = true;
            }
        }
        if node_is_new || name_changed {
            Self::index_name(&mut inner, uid, name);
        }

        // Structural change: new node or parent changed → full rebuild needed
        if node_is_new || parent_changed {
            inner.structure_dirty = true;
        } else {
            // Property-only changes: patch in-place
            if name_changed {
                Self::patch_name(&mut inner, uid, name);
            }
            if scope_changed {
                Self::patch_scope(&mut inner, uid, scope);
            }
            if widget_changed {
                Self::patch_widget(&mut inner, uid, &widget);
            }
        }

        if parent_changed && old_parent.is_none() {
            inner.confined_roots.remove(&uid);
        }
        if parent.is_none() && inner.root_uid == WidgetUid(0) && !inner.confined_roots.contains(&uid) {
            inner.root_uid = uid;
        }

        if old_parent != parent {
            if let Some(prev_parent_uid) = old_parent {
                if let Some(prev_parent) = inner.graph.get_mut(&prev_parent_uid) {
                    if let Some(pos) = prev_parent.children.iter().position(|child| *child == uid) {
                        prev_parent.children.remove(pos);
                        inner.structure_dirty = true;
                    }
                }
            }
        }

        if let Some(parent_uid) = parent {
            let mut replaced_same_name = Vec::new();
            let num_children = inner
                .graph
                .get(&parent_uid)
                .map(|p| p.children.len())
                .unwrap_or(0);
            if !allow_duplicate_sibling_names(name) {
                for i in 0..num_children {
                    let existing_uid = inner.graph.get(&parent_uid).unwrap().children[i];
                    if existing_uid == uid {
                        continue;
                    }
                    if let Some(existing_node) = inner.graph.get(&existing_uid) {
                        if existing_node.name == name {
                            replaced_same_name.push(existing_uid);
                        }
                    }
                }
            }
            if let Some(parent_node) = inner.graph.get_mut(&parent_uid) {
                if !parent_node.children.iter().any(|child| *child == uid) {
                    parent_node.children.push(uid);
                    inner.structure_dirty = true;
                }
                inner.dirty.insert(parent_uid);
            }

            if !replaced_same_name.is_empty() {
                if let Some(parent_node) = inner.graph.get_mut(&parent_uid) {
                    parent_node
                        .children
                        .retain(|child_uid| !replaced_same_name.contains(child_uid));
                }
                for old_uid in replaced_same_name {
                    let should_remove = inner
                        .graph
                        .get(&old_uid)
                        .map_or(false, |node| node.parent == Some(parent_uid));
                    if should_remove {
                        Self::remove_subtree(&mut inner, old_uid);
                    }
                }
                inner.structure_dirty = true;
            }
        }

        if node_is_new || widget_changed {
            inner.dirty.insert(uid);
        }

        if node_is_new || widget_changed || name_changed || scope_changed || parent_changed {
            Self::invalidate_path_cache_upward(&mut inner, uid);
            if let Some(old_parent) = old_parent {
                // The old parent merely lost an edge: its own barrier applies.
                Self::invalidate_path_cache_from_child_change(&mut inner, old_parent);
            }
        }
    }

    pub fn insert_child(&self, parent_uid: WidgetUid, name: LiveId, widget: WidgetRef) {
        if parent_uid == WidgetUid(0) || widget.is_empty() {
            return;
        }
        let Some(child_uid) = widget.try_widget_uid() else {
            return;
        };
        if child_uid == WidgetUid(0) {
            return;
        }
        let child_scope = widget.search_scope();

        let mut inner = self.inner.borrow_mut();

        if !inner.graph.contains_key(&parent_uid) {
            Self::note_placeholder_root(&mut inner, parent_uid);
            inner.graph.insert(
                parent_uid,
                GraphNode {
                    name: LiveId(0),
                    widget: WidgetWeakRef::default(),
                    placeholder: true,
                    scope: false,
                    parent: None,
                    children: Vec::new(),
                    nesting_depth: 0,
                    manual: false,
                },
            );
            if inner.root_uid == WidgetUid(0) {
                inner.root_uid = parent_uid;
            }
            inner.structure_dirty = true;
        }

        let mut old_parent = None;
        let mut child_is_new = false;
        let mut widget_changed = false;
        let mut name_changed = false;
        let mut scope_changed = false;
        let mut parent_changed = false;

        match inner.graph.get_mut(&child_uid) {
            Some(node) => {
                old_parent = node.parent;
                node.manual = true;
                if node.name != name {
                    node.name = name;
                    name_changed = true;
                }
                if node.placeholder || node.widget != widget {
                    node.widget = widget.downgrade();
                    node.placeholder = false;
                    widget_changed = true;
                }
                if node.scope != child_scope {
                    node.scope = child_scope;
                    scope_changed = true;
                }
                if node.parent != Some(parent_uid) {
                    node.parent = Some(parent_uid);
                    parent_changed = true;
                }
            }
            None => {
                inner.graph.insert(
                    child_uid,
                    GraphNode {
                        name,
                        widget: widget.downgrade(),
                        placeholder: false,
                        scope: child_scope,
                        parent: Some(parent_uid),
                        children: Vec::new(),
                        nesting_depth: 0,
                        manual: true,
                    },
                );
                child_is_new = true;
            }
        }
        if parent_changed && old_parent.is_none() {
            inner.confined_roots.remove(&child_uid);
        }
        if child_is_new || name_changed {
            Self::index_name(&mut inner, child_uid, name);
        }

        // A child inserted again is linked, no longer a detached one (see `detached`).
        if let Some(list) = inner.detached.get_mut(&parent_uid) {
            list.retain(|detached_uid| *detached_uid != child_uid);
            if list.is_empty() {
                inner.detached.remove(&parent_uid);
            }
        }

        // Structural: new node or parent changed
        if child_is_new || parent_changed {
            inner.structure_dirty = true;
        } else {
            // Property-only: patch in-place
            if name_changed {
                Self::patch_name(&mut inner, child_uid, name);
            }
            if scope_changed {
                Self::patch_scope(&mut inner, child_uid, child_scope);
            }
            if widget_changed {
                Self::patch_widget(&mut inner, child_uid, &widget);
            }
        }

        if old_parent != Some(parent_uid) {
            if let Some(prev_parent_uid) = old_parent {
                if let Some(prev_parent) = inner.graph.get_mut(&prev_parent_uid) {
                    if let Some(pos) = prev_parent
                        .children
                        .iter()
                        .position(|entry| *entry == child_uid)
                    {
                        prev_parent.children.remove(pos);
                        inner.structure_dirty = true;
                    }
                }
            }
        }

        let mut replaced_same_name = Vec::new();
        let num_children = inner
            .graph
            .get(&parent_uid)
            .map(|p| p.children.len())
            .unwrap_or(0);
        if !allow_duplicate_sibling_names(name) {
            for i in 0..num_children {
                let existing_uid = inner.graph.get(&parent_uid).unwrap().children[i];
                if existing_uid == child_uid {
                    continue;
                }
                if let Some(existing_node) = inner.graph.get(&existing_uid) {
                    if existing_node.name == name {
                        replaced_same_name.push(existing_uid);
                    }
                }
            }
        }
        if let Some(parent_node) = inner.graph.get_mut(&parent_uid) {
            if !parent_node.children.iter().any(|entry| *entry == child_uid) {
                parent_node.children.push(child_uid);
                inner.structure_dirty = true;
            }
        }

        if !replaced_same_name.is_empty() {
            if let Some(parent_node) = inner.graph.get_mut(&parent_uid) {
                parent_node
                    .children
                    .retain(|child_uid| !replaced_same_name.contains(child_uid));
            }
            for old_uid in replaced_same_name {
                let should_remove = inner
                    .graph
                    .get(&old_uid)
                    .map_or(false, |node| node.parent == Some(parent_uid));
                if should_remove {
                    Self::remove_subtree(&mut inner, old_uid);
                }
            }
            inner.structure_dirty = true;
        }

        inner.dirty.insert(child_uid);

        if child_is_new || name_changed || scope_changed || parent_changed {
            // The parent gained/kept an edge — its own barrier applies (a
            // skip-search list's new row is invisible above the list). The
            // child's climb re-covers the parent chain, but starting AT the
            // child, whose own flag is never a barrier.
            Self::invalidate_path_cache_from_child_change(&mut inner, parent_uid);
            Self::invalidate_path_cache_upward(&mut inner, child_uid);
            if let Some(old_parent) = old_parent {
                Self::invalidate_path_cache_from_child_change(&mut inner, old_parent);
            }
        }
    }

    /// Insert a child and recursively register all its descendants.
    /// Call this when the subtree is not borrowed (e.g. right after creation).
    pub fn insert_child_deep(&self, parent_uid: WidgetUid, name: LiveId, widget: WidgetRef) {
        self.insert_child(parent_uid, name, widget.clone());
        // Now recursively walk the subtree — widget was just created so not borrowed.
        let mut stack: Vec<(WidgetUid, WidgetRef)> = Vec::new();
        if let Some(uid) = widget.try_widget_uid() {
            if uid != WidgetUid(0) {
                stack.push((uid, widget));
            }
        }
        let mut children: Vec<(LiveId, WidgetRef)> = Vec::new();
        while let Some((current_uid, current_widget)) = stack.pop() {
            children.clear();
            if !current_widget.try_children(&mut |child_name, child| {
                if !child.is_empty() {
                    children.push((child_name, child));
                }
            }) {
                continue;
            }
            for (child_name, child_widget) in children.drain(..) {
                self.insert_child(current_uid, child_name, child_widget.clone());
                if let Some(child_uid) = child_widget.try_widget_uid() {
                    if child_uid != WidgetUid(0) {
                        stack.push((child_uid, child_widget));
                    }
                }
            }
        }
    }

    fn insert_confined_root(&self, widget: &WidgetRef) {
        let uid = widget.widget_uid();
        if uid == WidgetUid(0) {
            return;
        }
        let mut inner = self.inner.borrow_mut();
        if inner.graph.contains_key(&uid) {
            return;
        }

        // A root dropped before it ran an isolate has no VM retirement notification.
        // Only new registrations sweep, and only the registered roots need checking.
        let dead: Vec<_> = inner.confined_roots.iter().copied().filter(|root| {
            inner.graph.get(root).is_some_and(|node| node.widget.upgrade().is_none())
        }).collect();
        for root in dead {
            Self::remove_subtree(&mut inner, root);
        }
        inner.confined_roots.insert(uid);
        inner.graph.insert(uid, GraphNode {
            name: LiveId(0),
            widget: widget.downgrade(),
            placeholder: false,
            scope: widget.search_scope(),
            parent: None,
            children: Vec::new(),
            nesting_depth: 0,
            manual: false,
        });
        // Discover actual child edges. A later body replacement must be able to unlink them.
        let mut pending = vec![uid];
        while let Some(uid) = pending.pop() {
            inner.dirty.remove(&uid);
            Self::refresh_node_children(&mut inner, uid, &mut pending, false);
        }
    }

    pub(crate) fn bind_isolate_root(cx: &mut Cx, uid: WidgetUid) {
        get_or_init_state(cx).tree.inner.borrow_mut().isolate_roots.insert(uid);
    }

    /// Whether `uid` holds a live isolate's body: a lookup from there names the guest's widgets.
    pub(crate) fn is_isolate_root(&self, uid: WidgetUid) -> bool {
        self.inner.borrow().isolate_roots.contains(&uid)
    }

    pub(crate) fn retire_isolate_root(&self, uid: WidgetUid) {
        let mut inner = self.inner.borrow_mut();
        inner.isolate_roots.remove(&uid);
        // An isolate can also stop on a still-live Splash that will load another body.
        if inner.confined_roots.contains(&uid)
            && inner.graph.get(&uid).is_some_and(|node| node.widget.upgrade().is_none())
        {
            Self::remove_subtree(&mut inner, uid);
        }
    }

    #[cfg(test)]
    pub(crate) fn confined_root_count(&self) -> usize {
        self.inner.borrow().confined_roots.len()
    }

    #[cfg(test)]
    pub(crate) fn synced_flush_visits(&self) -> usize {
        self.sync_dirty();
        self.inner.borrow().flush_visits
    }

    /// "Re-read this node's children before answering anything." It is a
    /// hint that the GRAPH may be behind the widget tree — not a statement
    /// that anything actually changed, and widgets raise it every frame
    /// (a `PortalList` does it on every draw that recycles a row).
    ///
    /// It deliberately does NOT drop cached lookups. Dropping them here
    /// threw away every cached path under every ancestor — including the
    /// window root — so one recycling list turned every other lookup in the
    /// frame into a full tree walk. The dirty node is re-read before the
    /// next lookup consults the cache (see `flush_dirty`), and if that
    /// re-read finds a real change it invalidates precisely then.
    pub fn mark_dirty(&self, uid: WidgetUid) {
        if uid == WidgetUid(0) {
            return;
        }
        let mut inner = self.inner.borrow_mut();
        inner.dirty.insert(uid);
    }

    pub fn seed_from_widget(&self, widget: WidgetRef) {
        if widget.is_empty() {
            return;
        }

        let Some(uid) = widget.try_widget_uid() else {
            return;
        };
        if uid == WidgetUid(0) {
            return;
        }
        let scope = widget.search_scope();

        let mut inner = self.inner.borrow_mut();
        if let Some(node) = inner.graph.get_mut(&uid) {
            let mut widget_changed = false;
            let mut scope_changed = false;
            if node.placeholder || node.widget != widget {
                node.widget = widget.downgrade();
                node.placeholder = false;
                widget_changed = true;
            }
            if node.scope != scope {
                node.scope = scope;
                scope_changed = true;
            }
            // Property-only: patch in-place
            if widget_changed {
                inner.dirty.insert(uid);
                Self::patch_widget(&mut inner, uid, &widget);
            }
            if scope_changed {
                Self::patch_scope(&mut inner, uid, scope);
                Self::invalidate_path_cache(&mut inner, uid);
            }
            if inner.root_uid == WidgetUid(0) && inner.graph[&uid].parent.is_none() && !inner.confined_roots.contains(&uid) {
                inner.root_uid = uid;
            }
            return;
        }

        // New node → structural change
        inner.graph.insert(
            uid,
            GraphNode {
                name: LiveId(0),
                widget: widget.downgrade(),
                placeholder: false,
                scope,
                parent: None,
                children: Vec::new(),
                    nesting_depth: 0,
                    manual: false,
            },
        );
        if inner.root_uid == WidgetUid(0) {
            inner.root_uid = uid;
        }
        inner.dirty.insert(uid);
        inner.structure_dirty = true;
        Self::invalidate_path_cache(&mut inner, uid);
    }

    pub fn set_root_widget(&self, widget: WidgetRef) {
        if widget.is_empty() {
            return;
        }

        let Some(uid) = widget.try_widget_uid() else {
            return;
        };
        if uid == WidgetUid(0) {
            return;
        }
        let scope = widget.search_scope();

        let mut inner = self.inner.borrow_mut();
        let mut old_parent = None;
        let mut node_is_new = false;
        let mut widget_changed = false;
        let mut name_changed = false;
        let mut scope_changed = false;
        let mut parent_changed = false;

        match inner.graph.get_mut(&uid) {
            Some(node) => {
                old_parent = node.parent;
                if node.name != LiveId(0) {
                    node.name = LiveId(0);
                    name_changed = true;
                }
                if node.placeholder || node.widget != widget {
                    node.widget = widget.downgrade();
                    node.placeholder = false;
                    widget_changed = true;
                }
                if node.scope != scope {
                    node.scope = scope;
                    scope_changed = true;
                }
                if node.parent.is_some() {
                    node.parent = None;
                    parent_changed = true;
                }
            }
            None => {
                inner.graph.insert(
                    uid,
                    GraphNode {
                        name: LiveId(0),
                        widget: widget.downgrade(),
                        placeholder: false,
                        scope,
                        parent: None,
                        children: Vec::new(),
                    nesting_depth: 0,
                    manual: false,
                    },
                );
                node_is_new = true;
            }
        }

        if old_parent.is_some() {
            if let Some(prev_parent_uid) = old_parent {
                if let Some(prev_parent) = inner.graph.get_mut(&prev_parent_uid) {
                    if let Some(pos) = prev_parent.children.iter().position(|child| *child == uid) {
                        prev_parent.children.remove(pos);
                        inner.structure_dirty = true;
                    }
                }
            }
        }

        inner.confined_roots.remove(&uid);
        // Root change or new node or parent change → structural
        let root_changed = inner.root_uid != uid;
        if root_changed {
            inner.root_uid = uid;
            inner.structure_dirty = true;
        }

        if node_is_new || parent_changed {
            inner.structure_dirty = true;
        } else {
            // Property-only: patch in-place
            if name_changed {
                Self::patch_name(&mut inner, uid, LiveId(0));
            }
            if widget_changed {
                Self::patch_widget(&mut inner, uid, &widget);
            }
            if scope_changed {
                Self::patch_scope(&mut inner, uid, scope);
            }
        }

        inner.dirty.insert(uid);
        if node_is_new
            || widget_changed
            || name_changed
            || scope_changed
            || parent_changed
            || root_changed
        {
            Self::invalidate_path_cache_upward(&mut inner, uid);
            if let Some(old_parent) = old_parent {
                Self::invalidate_path_cache_from_child_change(&mut inner, old_parent);
            }
        }
    }

    pub fn refresh_from_borrowed<F>(&self, uid: WidgetUid, mut visit: F)
    where
        F: FnMut(&mut dyn FnMut(LiveId, WidgetRef)),
    {
        self.refresh_from_borrowed_dyn(uid, &mut visit)
    }

    /// The body of [`Self::refresh_from_borrowed`], compiled once instead of
    /// once per visitor closure (each widget type's lookups bring their own).
    pub(crate) fn refresh_from_borrowed_dyn(
        &self,
        uid: WidgetUid,
        visit: &mut dyn FnMut(&mut dyn FnMut(LiveId, WidgetRef)),
    ) {
        if uid == WidgetUid(0) {
            return;
        }

        // Release the tree borrow while visiting: children may perform nested lookups.
        let mut discovered_children =
            self.inner.borrow_mut().discovery_buffers.pop().unwrap_or_default();
        {
            let mut collect = |name: LiveId, child: WidgetRef| {
                if !child.is_empty() {
                    discovered_children.push((name, child));
                }
            };
            visit(&mut collect);
        }

        let mut inner = self.inner.borrow_mut();
        if !inner.graph.contains_key(&uid) {
            Self::note_placeholder_root(&mut inner, uid);
            inner.graph.insert(
                uid,
                GraphNode {
                    name: LiveId(0),
                    widget: WidgetWeakRef::default(),
                    placeholder: true,
                    scope: false,
                    parent: None,
                    children: Vec::new(),
                    nesting_depth: 0,
                    manual: false,
                },
            );
            if inner.root_uid == WidgetUid(0) {
                inner.root_uid = uid;
            }
            inner.structure_dirty = true;
        }

        let mut pending = Vec::new();
        if Self::refresh_node_children_from_discovered(
            &mut inner,
            uid,
            &mut pending,
            &mut discovered_children,
            false,
        ) {
            inner.dirty.remove(&uid);
            for child_uid in pending {
                inner.dirty.insert(child_uid);
            }
        } else {
            inner.dirty.insert(uid);
        }
        Self::return_discovered_children(&mut inner, discovered_children);
    }

    fn return_discovered_children(
        inner: &mut WidgetTreeInner,
        mut children: Vec<(LiveId, WidgetRef)>,
    ) {
        children.clear();
        // Keep a buffer per nested visitor so each depth can reuse its storage.
        inner.discovery_buffers.push(children);
    }

    fn sync_dirty(&self) {
        let mut inner = self.inner.borrow_mut();
        if inner.dirty.is_empty() && !inner.structure_dirty && !inner.dense_stale {
            return;
        }
        Self::flush_dirty(&mut inner, true);
        if inner.structure_dirty || inner.dense_stale {
            Self::rebuild_dense(&mut inner);
        }
    }

    /// Re-read every node whose children were flagged stale, so the graph
    /// matches the widget tree. Whatever this actually changes invalidates
    /// the path cache from inside `refresh_node_children_from_discovered`;
    /// what it does not change leaves the cache intact, which is the whole
    /// point — a list recycling its rows must not cost every other lookup
    /// in the frame a tree walk.
    ///
    /// Nodes that cannot be read right now (their widget is borrowed
    /// mid-draw) stay dirty and are retried by the next caller.
    fn flush_dirty(inner: &mut WidgetTreeInner, mark_structure_dirty: bool) {
        let mut pending = std::mem::take(&mut inner.refresh_pending);
        pending.extend(inner.dirty.drain());
        let mut retry = std::mem::take(&mut inner.refresh_retry);
        while let Some(uid) = pending.pop() {
            #[cfg(test)]
            { inner.flush_visits += 1; }
            if !Self::refresh_node_children(inner, uid, &mut pending, mark_structure_dirty) {
                retry.push(uid);
            }
        }
        inner.dirty.extend(retry.drain(..));
        inner.refresh_pending = pending;
        inner.refresh_retry = retry;
    }

    fn discard_stale_cache_item(inner: &mut WidgetTreeInner, uid: WidgetUid) {
        if uid == WidgetUid(0) || !inner.graph.contains_key(&uid) {
            return;
        }

        let parent_uid = inner.graph.get(&uid).and_then(|node| node.parent);
        if let Some(parent_uid) = parent_uid {
            if let Some(parent) = inner.graph.get_mut(&parent_uid) {
                parent.children.retain(|child_uid| *child_uid != uid);
            }
            // Re-walk the live parent children on next query so the cache can self-heal.
            inner.dirty.insert(parent_uid);
        } else if inner.root_uid == uid {
            inner.root_uid = WidgetUid(0);
        }

        Self::remove_subtree(inner, uid);
    }

    fn ensure_node_cached(inner: &mut WidgetTreeInner, uid: WidgetUid) -> bool {
        if uid == WidgetUid(0) {
            return false;
        }
        // One hash lookup, not three: this runs once per node of every tree
        // walk, so `contains_key` + `get` + `dirty.contains` was the single
        // hottest hashing site in the whole UI.
        let Some(node) = inner.graph.get(&uid) else {
            return false;
        };
        if !node.placeholder && node.widget.upgrade().is_none() {
            Self::discard_stale_cache_item(inner, uid);
            return false;
        }

        if inner.dirty.is_empty() || !inner.dirty.contains(&uid) {
            return true;
        }

        let mut pending = Vec::new();
        if !Self::refresh_node_children(inner, uid, &mut pending, false) {
            return false;
        }

        inner.dirty.remove(&uid);
        for child_uid in pending {
            inner.dirty.insert(child_uid);
        }

        inner.graph.contains_key(&uid)
    }

    /// Leading path segments may match ancestors up to AND INCLUDING the
    /// search root, never above it. The clamp is what lets the cache be
    /// invalidated by subtree: an entry rooted at R depends only on R's own
    /// name and R's subtree, so no mutation outside that subtree can go
    /// unnoticed by it. (Unclamped, [above, target] rooted at R matched via
    /// a node above R — and a rename of that node never invalidated R's
    /// cache, a stale answer waiting to happen.)
    fn verify_path_graph(
        inner: &WidgetTreeInner,
        remaining: &[LiveId],
        mut current: Option<WidgetUid>,
        root_uid: WidgetUid,
    ) -> bool {
        let mut above_root = false;
        for &segment in remaining.iter().rev() {
            if above_root {
                return false;
            }
            loop {
                let uid = match current {
                    Some(uid) => uid,
                    None => return false,
                };
                let Some(node) = inner.graph.get(&uid) else {
                    return false;
                };
                let at_root = uid == root_uid;
                if node.name == segment {
                    current = node.parent;
                    if at_root {
                        above_root = true;
                    }
                    break;
                }
                if at_root {
                    return false;
                }
                current = node.parent;
            }
        }
        true
    }

    /// Discarding a stale node leaves its live parent dirty with a shorter
    /// child list, while that parent's walk frame keeps iterating the OLD
    /// indices — the replacement subtree would only be seen by the NEXT
    /// query, and a subtree rebuilt several levels deep (the first draw
    /// replacing a panel) needs one query per level to heal. Re-walk the
    /// parent right away instead: its refresh reads the live children.
    fn requeue_parent_after_stale(
        inner: &WidgetTreeInner,
        uid: WidgetUid,
        parent: Option<WidgetUid>,
        root_uid: WidgetUid,
        visited: &mut HashSet<WidgetUid>,
        stack: &mut Vec<WalkFrame>,
    ) {
        // Only a discard removes the node; a refresh that could not borrow
        // leaves it in the graph (and dirty) for the next query.
        if inner.graph.contains_key(&uid) {
            return;
        }
        let Some(parent) = parent else {
            return;
        };
        if !inner.graph.contains_key(&parent) {
            return;
        }
        visited.remove(&parent);
        stack.push(WalkFrame {
            uid: parent,
            next_child_idx: 0,
            is_root: parent == root_uid,
        });
    }

    /// A flattened placeholder can list a child whose real parent is in a different tree.
    /// Follow those aliases only within the search origin's isolation boundary.
    fn private_foreign_child(
        inner: &WidgetTreeInner,
        parent: WidgetUid,
        child: WidgetUid,
        root: WidgetUid,
    ) -> bool {
        if inner.foreign_listers.is_empty() || !inner.foreign_listers.contains(&parent)
            || inner.graph.get(&child).and_then(|n| n.parent) == Some(parent)
        {
            return false;
        }
        let boundary = |mut uid| {
            for _ in 0..=inner.graph.len() {
                if inner.confined_roots.contains(&uid) || inner.isolate_roots.contains(&uid) {
                    return Some(uid);
                }
                uid = inner.graph.get(&uid)?.parent?;
            }
            None
        };
        boundary(child) != boundary(root)
    }

    fn find_within_graph(
        inner: &mut WidgetTreeInner,
        root_uid: WidgetUid,
        path: &[LiveId],
        exclude_subtree_root: Option<WidgetUid>,
    ) -> WidgetRef {
        Self::find_within_graph_with_skip(inner, root_uid, path, exclude_subtree_root, true)
    }

    fn find_within_graph_with_skip(
        inner: &mut WidgetTreeInner,
        root_uid: WidgetUid,
        path: &[LiveId],
        exclude_subtree_root: Option<WidgetUid>,
        respect_scope: bool,
    ) -> WidgetRef {
        if path.is_empty() || root_uid == WidgetUid(0) || exclude_subtree_root == Some(root_uid) {
            return WidgetRef::empty();
        }
        if !Self::ensure_node_cached(inner, root_uid) {
            return WidgetRef::empty();
        }

        let target = path[path.len() - 1];
        let mut visited = HashSet::new();
        let mut stack = vec![WalkFrame {
            uid: root_uid,
            next_child_idx: 0,
            is_root: true,
        }];

        while let Some(mut frame) = stack.pop() {
            if frame.next_child_idx == 0 {
                if !visited.insert(frame.uid) {
                    continue;
                }
                inner.stats.walk_nodes += 1;
                let parent_before = inner.graph.get(&frame.uid).and_then(|n| n.parent);
                if !Self::ensure_node_cached(inner, frame.uid) {
                    Self::requeue_parent_after_stale(
                        inner,
                        frame.uid,
                        parent_before,
                        root_uid,
                        &mut visited,
                        &mut stack,
                    );
                    continue;
                }

                let (name, parent_uid, scope) = match inner.graph.get(&frame.uid) {
                    Some(node) => (node.name, node.parent, node.scope),
                    None => continue,
                };

                // Skip matching the root node itself — find_within searches
                // *within* the subtree, so the root should not match.
                // Without this, if the root's name matches the target and
                // verify_path_graph traverses above root_uid to find a
                // matching ancestor, the root would be incorrectly returned.
                if !frame.is_root
                    && name == target
                    && (path.len() == 1
                        || Self::verify_path_graph(
                            inner,
                            &path[..path.len() - 1],
                            parent_uid,
                            root_uid,
                        ))
                {
                    let upgraded = inner
                        .graph
                        .get(&frame.uid)
                        .and_then(|node| node.widget.upgrade());
                    if let Some(widget) = upgraded {
                        return widget;
                    } else {
                        Self::discard_stale_cache_item(inner, frame.uid);
                        continue;
                    }
                }

                if respect_scope && !frame.is_root && scope {
                    for i in 0..path.len() - 1 {
                        if name == path[i]
                            && Self::verify_path_graph(inner, &path[..i], parent_uid, root_uid)
                        {
                            let found = Self::find_within_graph_with_skip(
                                inner,
                                frame.uid,
                                &path[i + 1..],
                                None,
                                true,
                            );
                            if !found.is_empty() {
                                return found;
                            }
                        }
                    }
                    continue;
                }
            }

            let next_child_uid = inner
                .graph
                .get(&frame.uid)
                .and_then(|node| node.children.get(frame.next_child_idx).copied());

            let Some(child_uid) = next_child_uid else {
                continue;
            };

            frame.next_child_idx += 1;
            stack.push(frame);
            if exclude_subtree_root == Some(child_uid)
                || Self::private_foreign_child(inner, frame.uid, child_uid, root_uid)
            {
                continue;
            }
            stack.push(WalkFrame {
                uid: child_uid,
                next_child_idx: 0,
                is_root: false,
            });
        }

        WidgetRef::empty()
    }

    /// Node `uid` is in the graph under `name` now (by_name). Unnamed nodes are not indexed.
    fn index_name(inner: &mut WidgetTreeInner, uid: WidgetUid, name: LiveId) {
        if name == LiveId(0) {
            return;
        }
        let uids = inner.by_name.entry(name).or_default();
        if !uids.contains(&uid) {
            uids.push(uid);
        }
    }

    /// collect_within_graph's answer from the name index: the nodes named like the path's
    /// last segment that the walk from `root_uid` would reach (below it, through children
    /// lists, no non-root scope node above them) in the walk's (preorder) order, with the
    /// path's leading segments verified as the walk does. None when only the walk can answer
    /// exactly: a dirty node (the walk refreshes it), an unnamed target, or a node on a
    /// candidate's way up whose widget is gone (the walk discards it and its subtree).
    fn collect_within_indexed(
        inner: &mut WidgetTreeInner,
        root_uid: WidgetUid,
        path: &[LiveId],
    ) -> Option<(Vec<WidgetRef>, Vec<ScopeHit>)> {
        let target = *path.last()?;
        if target == LiveId(0) || !inner.dirty.is_empty() {
            return None;
        }
        // a node listing children it did not adopt, at or below the root: only the walk follows it
        for &l in &inner.foreign_listers {
            let mut cur = Some(l);
            for _ in 0..=inner.graph.len() {
                let Some(c) = cur else { break };
                if c == root_uid {
                    return None;
                }
                cur = inner.graph.get(&c).and_then(|n| n.parent);
            }
        }
        enum Found {
            Match(WidgetRef),
            Scope(WidgetUid, usize),
        }
        let mut found: Vec<(Vec<usize>, Found)> = Vec::new();
        let mut visited = 0u64;
        // candidates: the nodes named like the last segment, and the scope nodes named like
        // an earlier one (the walk records those instead of descending into them)
        let mut candidates: Vec<(WidgetUid, Option<usize>)> = inner
            .by_name
            .get(&target)
            .map(|uids| uids.iter().map(|u| (*u, None)).collect())
            .unwrap_or_default();
        for (i, seg) in path[..path.len() - 1].iter().enumerate() {
            if let Some(uids) = inner.by_name.get(seg) {
                candidates.extend(uids.iter().map(|u| (*u, Some(i))));
            }
        }
        for (uid, entered) in candidates {
            if uid == root_uid {
                continue;
            }
            let Some(node) = inner.graph.get(&uid) else { continue };
            let want = match entered {
                None => target,
                Some(i) => path[i],
            };
            if node.name != want || (entered.is_some() && !node.scope) {
                continue;
            }
            let parent_uid = node.parent;
            // the way up to the root: child positions (the preorder rank), reachability
            let mut order = Vec::new();
            let mut cur = uid;
            let mut reached = false;
            for _ in 0..=inner.graph.len() {
                let n = inner.graph.get(&cur)?;
                visited += 1;
                if !n.placeholder && n.widget.upgrade().is_none() {
                    return None;
                }
                if cur == root_uid {
                    reached = true;
                    break;
                }
                let Some(p) = n.parent else { break };
                let pn = inner.graph.get(&p)?;
                let Some(idx) = pn.children.iter().position(|c| *c == cur) else { break };
                if p != root_uid && pn.scope {
                    break;
                }
                order.push(idx);
                cur = p;
            }
            if !reached {
                continue;
            }
            let ancestors = match entered {
                None => &path[..path.len() - 1],
                Some(i) => &path[..i],
            };
            if !ancestors.is_empty() && !Self::verify_path_graph(inner, ancestors, parent_uid, root_uid) {
                continue;
            }
            order.reverse();
            match entered {
                None => {
                    let Some(widget) = inner.graph.get(&uid).and_then(|n| n.widget.upgrade()) else { return None };
                    found.push((order, Found::Match(widget)));
                }
                Some(i) => found.push((order, Found::Scope(uid, i + 1))),
            }
        }
        inner.stats.walk_nodes += visited;
        found.sort_by(|a, b| a.0.cmp(&b.0));
        let mut widgets = Vec::new();
        let mut hits = Vec::new();
        for (_, f) in found {
            match f {
                Found::Match(w) => widgets.push(w),
                Found::Scope(uid, rest) => hits.push(ScopeHit { after: widgets.len(), uid, rest }),
            }
        }
        Some((widgets, hits))
    }

    fn collect_within_graph(
        inner: &mut WidgetTreeInner,
        root_uid: WidgetUid,
        path: &[LiveId],
        exclude_subtree_root: Option<WidgetUid>,
        results: &mut Vec<WidgetRef>,
    ) {
        Self::collect_within_graph_with_skip(
            inner,
            root_uid,
            path,
            exclude_subtree_root,
            results,
            true,
            None,
        )
    }

    fn collect_within_graph_with_skip(
        inner: &mut WidgetTreeInner,
        root_uid: WidgetUid,
        path: &[LiveId],
        exclude_subtree_root: Option<WidgetUid>,
        results: &mut Vec<WidgetRef>,
        respect_scope: bool,
        mut record: Option<&mut Vec<ScopeHit>>,
    ) {
        if path.is_empty() || root_uid == WidgetUid(0) || exclude_subtree_root == Some(root_uid) {
            return;
        }
        if !Self::ensure_node_cached(inner, root_uid) {
            return;
        }

        let target = path[path.len() - 1];
        let mut visited = HashSet::new();
        let mut stack = vec![WalkFrame {
            uid: root_uid,
            next_child_idx: 0,
            is_root: true,
        }];

        while let Some(mut frame) = stack.pop() {
            if frame.next_child_idx == 0 {
                if !visited.insert(frame.uid) {
                    continue;
                }
                inner.stats.walk_nodes += 1;
                let parent_before = inner.graph.get(&frame.uid).and_then(|n| n.parent);
                if !Self::ensure_node_cached(inner, frame.uid) {
                    Self::requeue_parent_after_stale(
                        inner,
                        frame.uid,
                        parent_before,
                        root_uid,
                        &mut visited,
                        &mut stack,
                    );
                    continue;
                }

                let (name, parent_uid, scope) = match inner.graph.get(&frame.uid) {
                    Some(node) => (node.name, node.parent, node.scope),
                    None => continue,
                };

                // Skip matching the root node itself — see find_within_graph.
                if !frame.is_root
                    && name == target
                    && (path.len() == 1
                        || Self::verify_path_graph(
                            inner,
                            &path[..path.len() - 1],
                            parent_uid,
                            root_uid,
                        ))
                {
                    let upgraded = inner
                        .graph
                        .get(&frame.uid)
                        .and_then(|node| node.widget.upgrade());
                    if let Some(widget) = upgraded {
                        results.push(widget);
                    } else {
                        Self::discard_stale_cache_item(inner, frame.uid);
                        continue;
                    }
                }

                if !respect_scope && inner.isolate_roots.contains(&frame.uid) {
                    continue;
                }
                if respect_scope && !frame.is_root && scope {
                    for i in 0..path.len() - 1 {
                        if name == path[i]
                            && Self::verify_path_graph(inner, &path[..i], parent_uid, root_uid)
                        {
                            if let Some(hits) = record.as_mut() {
                                hits.push(ScopeHit {
                                    after: results.len(),
                                    uid: frame.uid,
                                    rest: i + 1,
                                });
                            } else {
                                Self::collect_within_graph_with_skip(
                                    inner,
                                    frame.uid,
                                    &path[i + 1..],
                                    None,
                                    results,
                                    true,
                                    None,
                                );
                            }
                        }
                    }
                    continue;
                }
            }

            let next_child_uid = inner
                .graph
                .get(&frame.uid)
                .and_then(|node| node.children.get(frame.next_child_idx).copied());

            let Some(child_uid) = next_child_uid else {
                continue;
            };

            frame.next_child_idx += 1;
            stack.push(frame);
            if exclude_subtree_root == Some(child_uid)
                || Self::private_foreign_child(inner, frame.uid, child_uid, root_uid)
            {
                continue;
            }
            stack.push(WalkFrame {
                uid: child_uid,
                next_child_idx: 0,
                is_root: false,
            });
        }
    }

    /// The matches of `path` under `root_uid`; a path that names a scope node continues
    /// inside it, asked of the scope's own cache.
    fn find_all_within_cached_graph(
        inner: &mut WidgetTreeInner,
        root_uid: WidgetUid,
        path: &[LiveId],
    ) -> Vec<WidgetRef> {
        let (direct, hits) = Self::find_direct_cached_graph(inner, root_uid, path);
        if hits.is_empty() {
            return direct;
        }
        let mut out = Vec::with_capacity(direct.len());
        let mut taken = 0;
        for hit in hits {
            out.extend_from_slice(&direct[taken..hit.after]);
            taken = hit.after;
            out.extend(Self::find_all_within_cached_graph(inner, hit.uid, &path[hit.rest..]));
        }
        out.extend_from_slice(&direct[taken..]);
        out
    }

    /// The matches outside any scope node below `root_uid`, and the scope nodes the path
    /// enters (their insides not searched here). Cached per root: it depends on structure
    /// outside scopes only, which invalidates this root's cache.
    fn find_direct_cached_graph(
        inner: &mut WidgetTreeInner,
        root_uid: WidgetUid,
        path: &[LiveId],
    ) -> (Vec<WidgetRef>, Vec<ScopeHit>) {
        if path.is_empty() || root_uid == WidgetUid(0) || !inner.graph.contains_key(&root_uid) {
            return (Vec::new(), Vec::new());
        }
        // The cache may only be trusted over a graph that is up to date
        // with the widget tree, so settle the stale nodes first. This is
        // bounded by what actually changed (the recycling list's own
        // children), never by the size of the tree.
        if !inner.dirty.is_empty() {
            Self::flush_dirty(inner, false);
        }
        if !Self::ensure_node_cached(inner, root_uid) {
            return (Vec::new(), Vec::new());
        }

        inner.stats.lookups += 1;
        if let Some(live) = Self::cached_live_widgets(inner, root_uid, path) {
            return live;
        }
        if let Some((cached_matches, cached_scopes)) = Self::cached_path_matches(inner, root_uid, path) {
            if cached_matches.is_empty() && cached_scopes.is_empty() {
                // A cached MISS. Nothing that could create a match has
                // happened since it was stored (any such mutation removes
                // the entry), so answering from it is exact — and it is the
                // difference between one hash lookup and a full tree walk.
                return (Vec::new(), Vec::new());
            }
            let mut stale_uids = Vec::new();
            let mut live_matches = Vec::with_capacity(cached_matches.len());
            let mut live_widgets = Vec::with_capacity(cached_matches.len());
            // live matches before each old position, to move the scope hits with them
            let mut live_before = Vec::with_capacity(cached_matches.len() + 1);
            for cached in cached_matches {
                live_before.push(live_widgets.len());
                if let Some(widget) = cached.widget.upgrade() {
                    live_widgets.push(widget.clone());
                    live_matches.push(PathCacheMatch {
                        uid: cached.uid,
                        widget: widget.downgrade(),
                    });
                } else {
                    stale_uids.push(cached.uid);
                }
            }
            live_before.push(live_widgets.len());
            let live_scopes: Vec<ScopeHit> = cached_scopes
                .iter()
                .map(|hit| ScopeHit { after: live_before[hit.after], ..*hit })
                .collect();

            if stale_uids.is_empty() {
                return (live_widgets, live_scopes);
            }

            for stale_uid in stale_uids {
                Self::discard_stale_cache_item(inner, stale_uid);
            }
            // Drop only stale cache items; re-query below to repopulate.
            Self::store_path_matches(inner, root_uid, path, live_matches, live_scopes);
        }

        inner.stats.cache_misses += 1;
        // The walk itself can teach the graph about nodes it had not seen
        // (a dirty parent refreshed mid-walk). Those discoveries invalidate
        // the cache; storing this result afterwards would then persist an
        // answer derived from a graph that no longer matches the tree — for
        // a MISS, forever. Snapshot the epoch and only store an unchallenged
        // result.
        let epoch = inner.path_cache_epoch;
        let (results, hits) = match Self::collect_within_indexed(inner, root_uid, path) {
            // tests: the walk agrees, in order
            #[cfg(test)]
            Some((results, hits)) => {
                let mut walked = Vec::new();
                let mut walked_hits = Vec::new();
                Self::collect_within_graph_with_skip(
                    inner, root_uid, path, None, &mut walked, true, Some(&mut walked_hits),
                );
                let uids = |v: &[WidgetRef]| v.iter().map(|w| w.try_widget_uid()).collect::<Vec<_>>();
                assert_eq!(uids(&results), uids(&walked), "indexed lookup differs from the walk for {:?}", path);
                let key = |v: &[ScopeHit]| v.iter().map(|h| (h.after, h.uid, h.rest)).collect::<Vec<_>>();
                assert_eq!(key(&hits), key(&walked_hits), "indexed scope hits differ from the walk for {:?}", path);
                (results, hits)
            }
            #[cfg(not(test))]
            Some(found) => found,
            None => {
                let mut results = Vec::new();
                let mut hits = Vec::new();
                Self::collect_within_graph_with_skip(
                    inner, root_uid, path, None, &mut results, true, Some(&mut hits),
                );
                (results, hits)
            }
        };
        if inner.path_cache_epoch != epoch {
            inner.stats.stores_skipped += 1;
            return (results, hits);
        }
        let mut matches = Vec::with_capacity(results.len());
        // stored matches before each result, to move the scope hits with them
        let mut stored_before = Vec::with_capacity(results.len() + 1);
        for widget in &results {
            stored_before.push(matches.len());
            // A match whose uid cannot be read right now (its widget is mutably borrowed: a
            // lookup from inside that widget's own draw, e.g. a PortalList comparing itself
            // with `self.portal_list(..)` while the step holds it) is still a match. Leaving
            // it out would store a MISS (or a short list) that outlives the borrow: every
            // later lookup answers from it until an unrelated invalidation (SBXPLAY's dead
            // JOIN row). The answer is right, it just cannot be cached: store nothing.
            match widget.try_widget_uid() {
                Some(uid) if uid != WidgetUid(0) => matches.push(PathCacheMatch {
                    uid,
                    widget: widget.downgrade(),
                }),
                _ => {
                    inner.stats.stores_skipped += 1;
                    return (results, hits);
                }
            }
        }
        stored_before.push(matches.len());
        let stored_hits = hits
            .iter()
            .map(|hit| ScopeHit { after: stored_before[hit.after], ..*hit })
            .collect();
        Self::store_path_matches(inner, root_uid, path, matches, stored_hits);
        (results, hits)
    }

    fn refresh_node_children(
        inner: &mut WidgetTreeInner,
        uid: WidgetUid,
        pending: &mut Vec<WidgetUid>,
        mark_structure_dirty: bool,
    ) -> bool {
        let (parent_widget, parent_placeholder) = match inner.graph.get(&uid) {
            Some(node) => (node.widget.upgrade(), node.placeholder),
            None => return true,
        };
        if parent_placeholder {
            // Placeholder node (seeded from borrowed context without a WidgetRef):
            // keep existing child edges until a concrete WidgetRef is seeded.
            return true;
        }
        let Some(parent_widget) = parent_widget else {
            // Concrete widget no longer exists; remove stale subtree.
            Self::remove_subtree(inner, uid);
            return true;
        };

        let mut discovered_children = inner.discovery_buffers.pop().unwrap_or_default();
        if !parent_widget.try_children(&mut |name, child| {
            if !child.is_empty() {
                discovered_children.push((name, child));
            }
        }) {
            Self::return_discovered_children(inner, discovered_children);
            inner.dirty.insert(uid);
            return false;
        }

        let refreshed = Self::refresh_node_children_from_discovered(
            inner,
            uid,
            pending,
            &mut discovered_children,
            mark_structure_dirty,
        );
        Self::return_discovered_children(inner, discovered_children);
        if !refreshed {
            inner.dirty.insert(uid);
        }
        refreshed
    }

    fn discovered_children_unchanged(
        inner: &WidgetTreeInner,
        uid: WidgetUid,
        discovered: &[(LiveId, WidgetRef)],
    ) -> bool {
        let Some(parent) = inner.graph.get(&uid) else { return false };
        let mut next = 0;
        for (name, widget) in discovered {
            let Some(child_uid) = widget.try_widget_uid() else { return false };
            let Some(child) = inner.graph.get(&child_uid) else { return false };
            if child.name != *name || child.placeholder || child.widget != *widget
                || child.scope != widget.search_scope() || child.manual
                || (child.parent != Some(uid)
                    && !(parent.placeholder && child.parent.is_some()))
            {
                return false;
            }
            if parent.children.get(next) == Some(&child_uid) {
                next += 1;
            } else if !parent.children[..next].contains(&child_uid) {
                return false;
            }
        }
        // Unreported manual children remain linked after the reported children.
        parent.children[next..].iter().all(|child_uid| {
            inner.graph.get(child_uid).is_some_and(|child| {
                child.manual && child.parent == Some(uid) && child.widget.upgrade().is_some()
            })
        })
    }

    fn refresh_node_children_from_discovered(
        inner: &mut WidgetTreeInner,
        uid: WidgetUid,
        pending: &mut Vec<WidgetUid>,
        discovered_children: &mut Vec<(LiveId, WidgetRef)>,
        mark_structure_dirty: bool,
    ) -> bool {
        // Every child must report a uid before anything is touched; the
        // uid-less (zero) ones are dropped in place.
        for (_, child_widget) in discovered_children.iter() {
            if child_widget.try_widget_uid().is_none() {
                return false;
            }
        }
        discovered_children
            .retain(|(_, child_widget)| child_widget.try_widget_uid() != Some(WidgetUid(0)));

        if Self::discovered_children_unchanged(inner, uid, discovered_children) {
            return true;
        }

        let (old_children, parent_is_placeholder) = match inner.graph.get_mut(&uid) {
            Some(node) => (std::mem::take(&mut node.children), node.placeholder),
            None => return true,
        };

        let mut new_children: Vec<WidgetUid> = Vec::with_capacity(discovered_children.len());
        let mut invalidate_uid_cache = false;

        for (child_name, child_widget) in discovered_children.drain(..) {
            let Some(child_uid) = child_widget.try_widget_uid() else {
                continue;
            };
            if !new_children.iter().any(|entry| *entry == child_uid) {
                new_children.push(child_uid);
            }
            let child_scope = child_widget.search_scope();

            let mut old_parent = None;
            let mut child_is_new = false;
            let mut child_widget_changed = false;
            let mut child_name_changed = false;
            let mut lists_foreign = false;
            let mut child_scope_changed = false;
            let mut child_parent_changed = false;

            match inner.graph.get_mut(&child_uid) {
                Some(child_node) => {
                    old_parent = child_node.parent;
                    // The parent reports this child now, so it no longer needs
                    // manual-insert protection.
                    child_node.manual = false;
                    if child_node.name != child_name {
                        child_node.name = child_name;
                        child_name_changed = true;
                    }
                    if child_node.placeholder || child_node.widget != child_widget {
                        child_node.widget = child_widget.downgrade();
                        child_node.placeholder = false;
                        child_widget_changed = true;
                    }
                    if child_node.scope != child_scope {
                        child_node.scope = child_scope;
                        child_scope_changed = true;
                    }
                    // A placeholder root is a lookup anchored at a WidgetRef the
                    // tree flattens away (a FoldHeader's `header` View: its
                    // children are reported as the FoldHeader's own). It may
                    // LIST those children so the anchored search reaches them,
                    // but it must never adopt them: re-parenting them here
                    // removed them from their real parent's child list, and
                    // every later lookup from the root missed them.
                    let keep_real_parent = parent_is_placeholder
                        && child_node.parent.is_some_and(|p| p != uid);
                    if child_node.parent != Some(uid) && !keep_real_parent {
                        child_node.parent = Some(uid);
                        child_parent_changed = true;
                    }
                    lists_foreign = keep_real_parent;
                }
                None => {
                    inner.graph.insert(
                        child_uid,
                        GraphNode {
                            name: child_name,
                            widget: child_widget.downgrade(),
                            placeholder: false,
                            scope: child_scope,
                            parent: Some(uid),
                            children: Vec::new(),
                    nesting_depth: 0,
                    manual: false,
                        },
                    );
                    child_is_new = true;
                    invalidate_uid_cache = true;
                    if mark_structure_dirty {
                        inner.structure_dirty = true;
                    } else {
                        inner.dense_stale = true;
                    }
                }
            }
            if child_parent_changed && old_parent.is_none() {
                inner.confined_roots.remove(&child_uid);
            }
            if child_is_new || child_name_changed {
                Self::index_name(inner, child_uid, child_name);
            }
            if lists_foreign {
                inner.foreign_listers.insert(uid);
            }

            // Structural: new node or parent changed
            if child_parent_changed {
                invalidate_uid_cache = true;
                if mark_structure_dirty {
                    inner.structure_dirty = true;
                } else {
                    inner.dense_stale = true;
                }
            }

            if !child_is_new && !child_parent_changed {
                // Property-only: patch in-place. Lookups rooted AT the child
                // can use its own name as their outermost segment, so its
                // own map goes too, not only the ancestors'.
                if child_name_changed {
                    Self::patch_name(inner, child_uid, child_name);
                    Self::invalidate_path_cache(inner, child_uid);
                    invalidate_uid_cache = true;
                }
                if child_scope_changed {
                    Self::patch_scope(inner, child_uid, child_scope);
                    Self::invalidate_path_cache(inner, child_uid);
                    invalidate_uid_cache = true;
                }
                if child_widget_changed {
                    Self::patch_widget(inner, child_uid, &child_widget);
                }
            }

            if old_parent != Some(uid) && child_parent_changed {
                if let Some(prev_parent_uid) = old_parent {
                    if let Some(prev_parent) = inner.graph.get_mut(&prev_parent_uid) {
                        if let Some(pos) = prev_parent
                            .children
                            .iter()
                            .position(|entry| *entry == child_uid)
                        {
                            prev_parent.children.remove(pos);
                            if mark_structure_dirty {
                                inner.structure_dirty = true;
                            } else {
                                inner.dense_stale = true;
                            }
                        }
                    }
                }
            }

            if child_is_new || child_widget_changed {
                inner.dirty.insert(child_uid);
                pending.push(child_uid);
            }
        }

        // Recheck the `detached` children: remove the ones with nothing alive left in them, and
        // stop tracking any that got reported or inserted again, moved to another parent, or are already gone.
        let detached = if inner.detached.is_empty() { Vec::new() } else { inner.detached.remove(&uid).unwrap_or_default() };
        let mut still_detached = Vec::new();
        for old_uid in detached {
            if new_children.contains(&old_uid)
                || old_children.contains(&old_uid)
                || !inner.graph.get(&old_uid).is_some_and(|node| node.parent == Some(uid))
            {
                continue;
            }
            if !Self::remove_subtree_if_dead(inner, old_uid, mark_structure_dirty) {
                still_detached.push(old_uid);
            }
        }

        // A child inserted via insert_child_deep is owned outside the parent's
        // child vec, so children() never reports it. Losing it here unlinked
        // its whole subtree from every downward search (and the removal pass
        // below then deleted it), which silently killed name lookups inside
        // dynamically hosted subtrees. Keep the live ones linked.
        let mut unlinked = Vec::new();
        for old_uid in old_children.iter().copied() {
            if new_children.iter().any(|entry| *entry == old_uid) {
                continue;
            }
            let keep = inner.graph.get(&old_uid).map_or(false, |node| {
                node.manual && node.parent == Some(uid) && node.widget.upgrade().is_some()
            });
            if keep {
                new_children.push(old_uid);
            } else {
                unlinked.push(old_uid);
            }
        }

        // Compare against old_children (the original list before std::mem::take),
        // NOT node.children which is empty after the take.
        let parent_children_changed = old_children != new_children;

        if let Some(node) = inner.graph.get_mut(&uid) {
            node.children = new_children;
        }

        if parent_children_changed {
            invalidate_uid_cache = true;
            if mark_structure_dirty {
                inner.structure_dirty = true;
            } else {
                inner.dense_stale = true;
            }
        }

        if invalidate_uid_cache {
            // Everything folded into this flag happened at or below `uid`'s
            // children, so `uid` is a barrier when it is itself skip-search:
            // a recycling list's per-frame row churn ends here instead of
            // wiping every ancestor's cache (the app-level probes included).
            Self::invalidate_path_cache_from_child_change(inner, uid);
        }

        // Remove the children this widget stopped reporting (like dropped list rows), since nothing
        // else would. Outside a full sync, keep any with something alive in them (see `detached`):
        // a pooled row may come back, and lookups may still start at content held elsewhere.
        for unlinked_uid in unlinked {
            if !inner.graph.get(&unlinked_uid).is_some_and(|node| node.parent == Some(uid)) {
                continue;
            }
            if mark_structure_dirty {
                Self::remove_subtree(inner, unlinked_uid);
            } else if !Self::remove_subtree_if_dead(inner, unlinked_uid, false) {
                still_detached.push(unlinked_uid);
            }
        }
        if !still_detached.is_empty() && inner.graph.contains_key(&uid) {
            inner.detached.insert(uid, still_detached);
        }

        true
    }

    /// Removes the subtree at `uid` if nothing in it is alive, returning whether it's gone.
    ///
    /// That's one walk over the subtree, which checks each widget while collecting them.
    /// Outside a full sync, removing it only marks the dense index as stale, like any other change a lookup makes.
    fn remove_subtree_if_dead(inner: &mut WidgetTreeInner, uid: WidgetUid, mark_structure_dirty: bool) -> bool {
        // Most often the subtree's own widget is still alive (like a pooled row), so check that before walking it.
        if inner.graph.get(&uid).is_some_and(|node| node.widget.upgrade().is_some()) {
            return false;
        }
        let mut subtree = vec![uid];
        let mut next = 0;
        while let Some(&node_uid) = subtree.get(next) {
            next += 1;
            let Some(node) = inner.graph.get(&node_uid) else {
                continue;
            };
            if node.widget.upgrade().is_some() {
                return false;
            }
            let detached = inner.detached.get(&node_uid).into_iter().flatten();
            subtree.extend(node.children.iter().chain(detached).copied().filter(|child_uid| {
                inner.graph.get(child_uid).is_some_and(|child| child.parent == Some(node_uid))
            }));
        }
        for node_uid in subtree {
            Self::remove_node(inner, node_uid);
        }
        if mark_structure_dirty {
            inner.structure_dirty = true;
        } else {
            inner.dense_stale = true;
        }
        true
    }

    /// Tracks a new parentless placeholder at `uid`, sweeping out the dead ones now and then.
    ///
    /// A sweep happens once there are twice as many as the last sweep kept (amortized O(1) per
    /// placeholder), and removes the ones with nothing alive in them. A live but childless widget
    /// loses its placeholder too, but its next lookup makes a new one.
    fn note_placeholder_root(inner: &mut WidgetTreeInner, uid: WidgetUid) {
        let sweep_at = (2 * inner.placeholder_roots_kept).max(MIN_PLACEHOLDER_ROOTS_TO_SWEEP);
        if inner.placeholder_roots.len() >= sweep_at {
            let mut roots = std::mem::take(&mut inner.placeholder_roots);
            let mut seen = HashSet::new();
            roots.retain(|&root| {
                // Stop tracking duplicates and anything that's gone or not a parentless placeholder.
                if !seen.insert(root) {
                    return false;
                }
                let Some(node) = inner.graph.get(&root).filter(|node| node.placeholder && node.parent.is_none()) else {
                    return false;
                };
                // A placeholder has no ref to its widget, but if any child it lists is still alive,
                // that widget likely is too. This includes children parented elsewhere, like the
                // fold_button that a FoldHeader's header lists.
                let lists_live_child = node.children.iter().any(|child_uid| {
                    inner.graph.get(child_uid).is_some_and(|child| child.widget.upgrade().is_some())
                });
                root == inner.root_uid || lists_live_child || !Self::remove_subtree_if_dead(inner, root, true)
            });
            inner.placeholder_roots_kept = roots.len();
            inner.placeholder_roots = roots;
        }
        inner.placeholder_roots.push(uid);
    }

    fn remove_subtree(inner: &mut WidgetTreeInner, uid: WidgetUid) {
        let mut pending = SmallVec::<[WidgetUid; 1]>::new();
        pending.push(uid);
        while let Some(uid) = pending.pop() {
            let Some((node, detached)) = Self::remove_node(inner, uid) else { continue };
            inner.structure_dirty = true;
            pending.extend(node.children.into_iter().chain(detached).rev().filter(|child_uid| {
                inner.graph.get(child_uid).is_some_and(|child| child.parent == Some(uid))
            }));
        }
    }

    /// Takes `uid` out of the graph and everything else that keeps it, like the name index,
    /// returning its node and its `detached` children (which are still in the graph).
    fn remove_node(inner: &mut WidgetTreeInner, uid: WidgetUid) -> Option<(GraphNode, Vec<WidgetUid>)> {
        let node = inner.graph.remove(&uid)?;
        if node.parent.is_none() {
            inner.confined_roots.remove(&uid);
        }
        if let Some(uids) = inner.by_name.get_mut(&node.name) {
            uids.retain(|u| *u != uid);
            if uids.is_empty() {
                inner.by_name.remove(&node.name);
            }
        }
        inner.foreign_listers.remove(&uid);
        if !inner.dirty.is_empty() {
            inner.dirty.remove(&uid);
        }
        inner.path_cache.remove(&uid);
        let detached = if inner.detached.is_empty() { Vec::new() } else { inner.detached.remove(&uid).unwrap_or_default() };
        Some((node, detached))
    }

    /// Host-visible forest, in lookup order: the UI root first, then other public roots.
    fn host_roots(inner: &WidgetTreeInner) -> Vec<WidgetUid> {
        let mut roots = Vec::new();
        if inner.graph.get(&inner.root_uid).is_some_and(|node| node.parent.is_none())
            && !inner.confined_roots.contains(&inner.root_uid)
        {
            roots.push(inner.root_uid);
        }
        roots.extend(inner.graph.iter().filter_map(|(&uid, node)| {
            (node.parent.is_none() && uid != inner.root_uid && !inner.confined_roots.contains(&uid))
                .then_some(uid)
        }));
        roots
    }

    fn rebuild_dense(inner: &mut WidgetTreeInner) {
        inner.names.clear();
        inner.subtree_end.clear();
        inner.scope.clear();
        inner.nodes.clear();
        inner.uid_map.clear();
        inner.path_cache.clear();

        if inner.graph.is_empty() {
            inner.root_uid = WidgetUid(0);
            inner.structure_dirty = false;
            inner.dense_stale = false;
            return;
        }

        let roots = Self::host_roots(inner);
        inner.root_uid = roots.first().copied().unwrap_or_default();

        // Reserve capacity based on graph size to avoid repeated reallocation
        let cap = inner.graph.len();
        inner.names.reserve(cap);
        inner.subtree_end.reserve(cap);
        inner.scope.reserve(cap);
        inner.nodes.reserve(cap);
        inner.uid_map.reserve(cap);

        for uid in roots {
            Self::build_dense_from_iterative(inner, uid, NONE);
        }
        inner.structure_dirty = false;
        inner.dense_stale = false;
    }

    /// Iterative DFS dense-index builder. Reads children by index directly from
    /// the graph — no Vec cloning, no recursive stack frames.
    fn build_dense_from_iterative(
        inner: &mut WidgetTreeInner,
        root_uid: WidgetUid,
        root_parent_idx: u32,
    ) {
        #[derive(Clone, Copy)]
        struct DenseFrame {
            uid: WidgetUid,
            dense_idx: u32,
            child_pos: u32,
            num_children: u32,
        }

        let mut frames: Vec<DenseFrame> = Vec::with_capacity(64);

        // Emit root node
        if inner.uid_map.contains_key(&root_uid) {
            return; // Already visited (cycle guard)
        }
        let Some(root_node) = inner.graph.get(&root_uid) else {
            return;
        };

        let root_dense_idx = inner.names.len() as u32;
        inner.names.push(root_node.name);
        inner.subtree_end.push(root_dense_idx + 1); // placeholder
        inner.scope.push(root_node.scope);
        inner.nodes.push(WidgetTreeNode {
            uid: root_uid,
            widget: root_node.widget.clone(),
            parent: root_parent_idx,
        });
        inner.uid_map.insert(root_uid, root_dense_idx);

        let root_num_children = root_node.children.len() as u32;
        frames.push(DenseFrame {
            uid: root_uid,
            dense_idx: root_dense_idx,
            child_pos: 0,
            num_children: root_num_children,
        });

        while let Some(frame) = frames.last_mut() {
            if frame.child_pos >= frame.num_children {
                // All children processed — fixup subtree_end
                let dense_idx = frame.dense_idx;
                inner.subtree_end[dense_idx as usize] = inner.names.len() as u32;
                frames.pop();
                continue;
            }

            // Get next child uid from the graph (borrow graph, read child at position)
            let child_pos = frame.child_pos as usize;
            frame.child_pos += 1;
            let parent_dense_idx = frame.dense_idx;
            let parent_uid = frame.uid;

            let child_uid = match inner.graph.get(&parent_uid) {
                Some(parent_node) if child_pos < parent_node.children.len() => {
                    parent_node.children[child_pos]
                }
                _ => continue, // parent removed or child index out of bounds
            };

            // Skip if already visited (cycle guard) or not in graph
            if inner.uid_map.contains_key(&child_uid) {
                continue;
            }
            let Some(child_node) = inner.graph.get(&child_uid) else {
                continue;
            };

            // Flattened lookup placeholders may also list a child owned by another tree.
            if child_node.parent != Some(parent_uid) {
                continue;
            }

            // Emit child node
            let child_dense_idx = inner.names.len() as u32;
            inner.names.push(child_node.name);
            inner.subtree_end.push(child_dense_idx + 1); // placeholder
            inner.scope.push(child_node.scope);
            inner.nodes.push(WidgetTreeNode {
                uid: child_uid,
                widget: child_node.widget.clone(),
                parent: parent_dense_idx,
            });
            inner.uid_map.insert(child_uid, child_dense_idx);

            let child_num_children = child_node.children.len() as u32;
            if child_num_children > 0 {
                frames.push(DenseFrame {
                    uid: child_uid,
                    dense_idx: child_dense_idx,
                    child_pos: 0,
                    num_children: child_num_children,
                });
            } else {
                // Leaf node — subtree_end is already correct (idx + 1)
            }
        }
    }

    pub fn find_within_from_borrowed<F>(
        &self,
        root_uid: WidgetUid,
        path: &[LiveId],
        mut visit: F,
    ) -> WidgetRef
    where
        F: FnMut(&mut dyn FnMut(LiveId, WidgetRef)),
    {
        self.refresh_from_borrowed_dyn(root_uid, &mut visit);
        self.find_within(root_uid, path)
    }

    pub fn find_all_within_from_borrowed<F>(
        &self,
        root_uid: WidgetUid,
        path: &[LiveId],
        mut visit: F,
    ) -> Vec<WidgetRef>
    where
        F: FnMut(&mut dyn FnMut(LiveId, WidgetRef)),
    {
        self.refresh_from_borrowed_dyn(root_uid, &mut visit);
        self.find_all_within(root_uid, path)
    }

    pub fn find_flood_from_borrowed<F>(
        &self,
        origin_uid: WidgetUid,
        path: &[LiveId],
        mut visit: F,
    ) -> WidgetRef
    where
        F: FnMut(&mut dyn FnMut(LiveId, WidgetRef)),
    {
        self.refresh_from_borrowed_dyn(origin_uid, &mut visit);
        self.find_flood(origin_uid, path)
    }

    pub fn find_all_flood_from_borrowed<F>(
        &self,
        origin_uid: WidgetUid,
        path: &[LiveId],
        mut visit: F,
    ) -> Vec<WidgetRef>
    where
        F: FnMut(&mut dyn FnMut(LiveId, WidgetRef)),
    {
        self.refresh_from_borrowed_dyn(origin_uid, &mut visit);
        self.find_all_flood(origin_uid, path)
    }

    /// Record ambiguous single-widget lookups in memory and optionally append them to a file.
    pub fn check_lookup_clashes(&self, file: Option<PathBuf>) {
        let mut inner = self.inner.borrow_mut();
        inner.lookup_clashes.get_or_insert_with(Default::default).file = file;
    }

    /// Return the clash reports in the order the lookups first encountered them.
    pub fn lookup_clashes(&self) -> Vec<String> {
        self.inner.borrow().lookup_clashes.as_ref()
            .map(|check| check.lines.clone())
            .unwrap_or_default()
    }

    fn report_lookup_clash(inner: &mut WidgetTreeInner, root_uid: WidgetUid, path: &[LiveId]) {
        let stats = inner.stats;
        let matches = Self::find_all_within_cached_graph(inner, root_uid, path);
        inner.stats = stats;
        if matches.len() < 2 {
            return;
        }
        let mut uids = Vec::with_capacity(matches.len());
        for widget in matches {
            let Some(uid) = widget.try_widget_uid().filter(|uid| *uid != WidgetUid(0)) else {
                return;
            };
            uids.push(uid);
        }
        let check = inner.lookup_clashes.as_mut().unwrap();
        if !check.seen.insert((path.to_vec(), uids.clone())) {
            return;
        }
        let widget_path = |uid| {
            let mut names = Vec::new();
            let mut current = Some(uid);
            for _ in 0..inner.graph.len() {
                let Some(node) = current.and_then(|id| inner.graph.get(&id)) else { break };
                if node.name != LiveId(0) {
                    names.push(live_id_token(node.name));
                }
                current = node.parent;
            }
            names.reverse();
            names.join(".")
        };
        let query = path.iter().copied().map(live_id_token).collect::<Vec<_>>().join(".");
        let paths = uids.iter()
            .map(|&uid| format!("{} (uid {})", widget_path(uid), uid.0))
            .collect::<Vec<_>>().join(", ");
        let line = format!(
            "lookup clash: ids!({query}) from {} matches {}: {paths}",
            widget_path(root_uid), uids.len()
        );
        if let Some(file) = &check.file {
            if let Err(err) = OpenOptions::new().create(true).append(true).open(file)
                .and_then(|mut out| writeln!(out, "{line}"))
            {
                log!("could not append lookup clash to {}: {err}", file.display());
            }
        }
        log!("{line}");
        check.lines.push(line);
    }

    /// Find a widget within the subtree of `root_uid` by matching a path of LiveIds.
    /// Returns the first match in depth-first preorder, visiting children in order.
    pub fn find_within(&self, root_uid: WidgetUid, path: &[LiveId]) -> WidgetRef {
        let widget = self.find_within_unchecked(root_uid, path);
        let mut inner = self.inner.borrow_mut();
        if inner.lookup_clashes.is_some() {
            Self::report_lookup_clash(&mut inner, root_uid, path);
        }
        widget
    }

    /// [`Self::find_within`] for a caller that compares the widget found with the one it means,
    /// so that other widgets of that name are no clash.
    pub(crate) fn find_within_unchecked(&self, root_uid: WidgetUid, path: &[LiveId]) -> WidgetRef {
        let mut inner = self.inner.borrow_mut();
        if path.is_empty() || root_uid == WidgetUid(0) || !inner.graph.contains_key(&root_uid) {
            return WidgetRef::empty();
        }
        if !inner.dirty.is_empty() {
            Self::flush_dirty(&mut inner, false);
        }
        if let Some((widget, lookups)) = Self::cached_first_widget(&inner, root_uid, path) {
            inner.stats.lookups += lookups;
            widget.unwrap_or_else(WidgetRef::empty)
        } else {
            let results = Self::find_all_within_cached_graph(&mut inner, root_uid, path);
            results.into_iter().next().unwrap_or_else(WidgetRef::empty)
        }
    }

    /// Find all widgets matching path within the subtree of `root_uid`.
    pub fn find_all_within(&self, root_uid: WidgetUid, path: &[LiveId]) -> Vec<WidgetRef> {
        let mut inner = self.inner.borrow_mut();
        Self::find_all_within_cached_graph(&mut inner, root_uid, path)
    }

    /// Search all host roots, including ordinary search scopes. An isolate's body is
    /// private even when its Splash is hosted in one of those scopes.
    pub fn find_all_anywhere_including_skipped(&self, path: &[LiveId]) -> Vec<WidgetRef> {
        let mut results = Vec::new();
        if path.is_empty() {
            return results;
        }

        self.sync_dirty();

        let mut inner = self.inner.borrow_mut();
        let roots = Self::host_roots(&inner);

        let mut seen = HashSet::new();
        for root_uid in roots {
            let mut root_results = Vec::new();
            Self::collect_within_graph_with_skip(
                &mut inner,
                root_uid,
                path,
                None,
                &mut root_results,
                false,
                None,
            );
            for widget in root_results {
                let uid = widget.widget_uid();
                if uid != WidgetUid(0) && seen.insert(uid) {
                    results.push(widget);
                }
            }
        }
        results
    }

    /// Path-lookup counters since process start. `walk_nodes` staying flat
    /// across repeated lookups is the property that keeps a per-frame UI
    /// sync cheap: a warm cache answers with a hash probe, a cold one walks
    /// every node under the entrypoint.
    pub fn stats(&self) -> WidgetTreeStats {
        self.inner.borrow().stats
    }

    /// Look up a widget by its UID.
    pub fn widget(&self, uid: WidgetUid) -> WidgetRef {
        let mut inner = self.inner.borrow_mut();
        if !Self::ensure_node_cached(&mut inner, uid) {
            return WidgetRef::empty();
        }
        let upgraded = inner.graph.get(&uid).and_then(|node| node.widget.upgrade());
        if let Some(widget) = upgraded {
            widget
        } else {
            Self::discard_stale_cache_item(&mut inner, uid);
            WidgetRef::empty()
        }
    }

    /// Build the path of LiveIds from root to the node with the given UID.
    /// Stamp the plane a widget drew on (exploded view only — see
    /// `WidgetRef::draw_walk`).
    pub fn note_nesting_depth(&self, uid: WidgetUid, depth: usize) {
        let mut inner = self.inner.borrow_mut();
        if let Some(node) = inner.graph.get_mut(&uid) {
            node.nesting_depth = depth as u32;
        }
    }

    pub fn parent_of(&self, uid: WidgetUid) -> Option<WidgetUid> {
        self.inner.borrow().graph.get(&uid).and_then(|n| n.parent)
    }

    pub fn name_of(&self, uid: WidgetUid) -> Option<LiveId> {
        self.inner.borrow().graph.get(&uid).map(|n| n.name)
    }

    /// The names that write `uid` unambiguously: its own scope ancestors, outermost first,
    /// then its own name ("show.chat" for `chat` inside scope `show`).
    pub fn scope_path(&self, uid: WidgetUid) -> Vec<LiveId> {
        let inner = self.inner.borrow();
        let mut names = Vec::new();
        let mut cur = Some(uid);
        let mut first = true;
        for _ in 0..=inner.graph.len() {
            let Some(node) = cur.and_then(|c| inner.graph.get(&c)) else { break };
            if first || node.scope {
                names.push(node.name);
            }
            first = false;
            cur = node.parent;
        }
        names.reverse();
        names
    }

    /// The plane a widget last drew on while the exploded view was up.
    pub fn nesting_depth(&self, uid: WidgetUid) -> Option<usize> {
        let inner = self.inner.borrow();
        inner
            .graph
            .get(&uid)
            .filter(|n| n.nesting_depth > 0)
            .map(|n| n.nesting_depth as usize)
    }

    pub fn path_to(&self, uid: WidgetUid) -> Vec<LiveId> {
        self.sync_dirty();
        let mut inner = self.inner.borrow_mut();
        if !Self::ensure_node_cached(&mut inner, uid) {
            return Vec::new();
        }

        let mut path = Vec::new();
        let mut current = Some(uid);
        while let Some(cur_uid) = current {
            let Some(node) = inner.graph.get(&cur_uid) else {
                break;
            };
            path.push(node.name);
            current = node.parent;
        }
        path.reverse();
        path
    }

    /// Flood-fill search: find a widget by path starting from `origin_uid`,
    /// expanding outward through parent links.
    pub fn find_flood(&self, origin_uid: WidgetUid, path: &[LiveId]) -> WidgetRef {
        if path.is_empty() {
            return WidgetRef::empty();
        }

        self.sync_dirty();

        let mut inner = self.inner.borrow_mut();
        let mut visited_roots = HashSet::new();

        if inner.graph.contains_key(&origin_uid) {
            let mut current_uid = origin_uid;
            let mut exclude_subtree = None;
            loop {
                visited_roots.insert(current_uid);
                let found = Self::find_within_graph(&mut inner, current_uid, path, exclude_subtree);
                if !found.is_empty() {
                    return found;
                }

                let parent_uid = inner.graph.get(&current_uid).and_then(|node| node.parent);
                let Some(parent_uid) = parent_uid else {
                    if inner.confined_roots.contains(&current_uid) {
                        return WidgetRef::empty();
                    }
                    break;
                };
                exclude_subtree = Some(current_uid);
                current_uid = parent_uid;
            }
        }

        let roots = Self::host_roots(&inner);

        for root_uid in roots {
            if visited_roots.contains(&root_uid) {
                continue;
            }
            let found = Self::find_within_graph(&mut inner, root_uid, path, None);
            if !found.is_empty() {
                return found;
            }
        }

        WidgetRef::empty()
    }

    /// Flood-fill search returning all matches, expanding outward from `origin_uid`.
    pub fn find_all_flood(&self, origin_uid: WidgetUid, path: &[LiveId]) -> Vec<WidgetRef> {
        let mut results = Vec::new();
        if path.is_empty() {
            return results;
        }

        self.sync_dirty();

        let mut inner = self.inner.borrow_mut();
        let mut visited_roots = HashSet::new();

        if inner.graph.contains_key(&origin_uid) {
            let mut current_uid = origin_uid;
            let mut exclude_subtree = None;
            loop {
                visited_roots.insert(current_uid);
                Self::collect_within_graph(
                    &mut inner,
                    current_uid,
                    path,
                    exclude_subtree,
                    &mut results,
                );

                let parent_uid = inner.graph.get(&current_uid).and_then(|node| node.parent);
                let Some(parent_uid) = parent_uid else {
                    if inner.confined_roots.contains(&current_uid) {
                        return results;
                    }
                    break;
                };
                exclude_subtree = Some(current_uid);
                current_uid = parent_uid;
            }
        }

        let roots = Self::host_roots(&inner);

        for root_uid in roots {
            if visited_roots.contains(&root_uid) {
                continue;
            }
            Self::collect_within_graph(&mut inner, root_uid, path, None, &mut results);
        }

        results
    }

    /// Check if the tree is empty (no indexed nodes yet).
    pub fn is_empty(&self) -> bool {
        self.sync_dirty();
        self.inner.borrow().names.is_empty()
    }

    pub fn root_uid(&self) -> WidgetUid {
        self.sync_dirty();
        self.inner.borrow().root_uid
    }



    /// `semantic_path` after reading what the graph has not yet: for after a frame drew, when
    /// no widget is borrowed (the a11y path resolver).
    fn semantic_path_synced(&self, uid: WidgetUid, window: WidgetUid) -> Option<String> {
        self.sync_dirty();
        self.semantic_path(uid, window).ok()
    }

    /// The dotted path of named widgets from `window` down to `uid`, read from the graph
    /// without borrowing widgets that are currently drawing. `Err` holds the path as far as
    /// the graph reaches while a widget on the way is not in it yet: one made inside its
    /// parent's draw (a popover's content on its first open) is read into the graph only once
    /// that parent is no longer borrowed.
    pub(crate) fn semantic_path(&self, uid: WidgetUid, window: WidgetUid) -> Result<String, String> {
        let inner = self.inner.borrow();
        let mut names = Vec::new();
        let mut current = Some(uid);
        let mut whole = true;
        while let Some(id) = current {
            if id == window { break; }
            let Some(node) = inner.graph.get(&id) else {
                whole = false;
                break;
            };
            if node.parent.is_none() && inner.confined_roots.contains(&id) {
                // This tree has no path in the window. Its empty path is final, so the
                // accessibility resolver need not retry it after every frame.
                return Ok(String::new());
            }
            if node.name != LiveId(0) { names.push(node.name); }
            current = node.parent;
        }
        let path = names.into_iter().rev().map(live_id_token).collect::<Vec<_>>().join(".");
        if whole { Ok(path) } else { Err(path) }
    }



    /// The window-relative id path (named widgets only) and
    /// the type of each widget in `uids` (frame capture attribution).
    pub fn uid_paths(&self, cx: &Cx, uids: &[u64]) -> Vec<(u64, String, String)> {
        if uids.is_empty() {
            return Vec::new();
        }
        self.sync_dirty();
        let inner = self.inner.borrow();
        let registry = cx.components.get::<WidgetRegistry>();
        let mut paths: Vec<String> = Vec::with_capacity(inner.nodes.len());
        let mut out = Vec::new();
        for (index, node) in inner.nodes.iter().enumerate() {
            let parent = if node.parent == NONE { String::new() } else { paths[node.parent as usize].clone() };
            let widget = node.widget.upgrade();
            let name = inner.names[index];
            let path = if widget.as_ref().is_some_and(|w| w.borrow::<Window>().is_some()) {
                String::new()
            } else if name != LiveId(0) {
                if parent.is_empty() { live_id_token(name) } else { format!("{parent}.{}", live_id_token(name)) }
            } else {
                parent
            };
            if uids.contains(&node.uid.0) {
                let kind = widget
                    .as_ref()
                    .and_then(|w| w.widget_type_id())
                    .and_then(|t| registry.map.get(&t).map(|(info, _)| live_id_token(info.name)))
                    .unwrap_or_else(|| "-".into());
                out.push((node.uid.0, path.clone(), kind));
            }
            paths.push(path);
        }
        out
    }



    /// The live widget hierarchy flattened depth-first for the tweaker's
    /// tree tab: (uid, name, type, depth). Live nodes in the host forest appear; depth
    /// is the tree distance from its window root. A row whose widget is an
    /// inspector says so, read from its type rather than its name, so the
    /// tree tab can leave every inspector out without guessing.
    pub fn flat_tree(&self, cx: &Cx) -> Vec<FlatTreeRow> {
        self.sync_dirty();
        let inner = self.inner.borrow();
        let widget_type_names = widget_type_names(cx);
        let n = inner.nodes.len();
        let mut children: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut roots: Vec<usize> = Vec::new();
        for (index, node) in inner.nodes.iter().enumerate() {
            let parent = node.parent as usize;
            if parent < n && parent != index {
                children[parent].push(index);
            } else {
                roots.push(index);
            }
        }
        let mut out = Vec::new();
        let mut stack: Vec<(usize, u32)> = roots.iter().rev().map(|r| (*r, 0)).collect();
        while let Some((index, depth)) = stack.pop() {
            let node = &inner.nodes[index];
            let Some(widget) = node.widget.upgrade() else {
                continue;
            };
            let name = inner.names[index];
            let type_id = widget.widget_type_id();
            let ty = type_id
                .and_then(|type_id| widget_type_names.get(&type_id).copied())
                .unwrap_or(LiveId(0));
            out.push(FlatTreeRow {
                uid: widget.widget_uid().0,
                name: live_id_token(name),
                ty: live_id_token(ty),
                depth,
                has_children: !children[index].is_empty(),
                inspector: WidgetHooks::is_inspector(cx, type_id),
            });
            for child in children[index].iter().rev() {
                stack.push((*child, depth + 1));
            }
        }
        out
    }


}

// ============================================================================
// WidgetTreeState
// ============================================================================

#[derive(Default)]
pub struct WidgetTreeState {
    pub tree: WidgetTree,
}

impl WidgetTreeState {
    fn get_or_init(cx: &mut Cx) -> &mut WidgetTreeState {
        if cx.widget_tree_ptr.is_null() {
            let boxed = Box::new(WidgetTreeState::default());
            if let Some(path) = std::env::var_os("MAKEPAD_LOOKUP_CLASHES").filter(|path| !path.is_empty()) {
                boxed.tree.check_lookup_clashes(Some(PathBuf::from(path)));
            }
            cx.widget_tree_ptr = Box::into_raw(boxed) as *mut ();
            makepad_platform::a11y::set_path_resolver(|cx, uid, window| cx.widget_tree().semantic_path_synced(WidgetUid(uid), WidgetUid(window)));
        }
        unsafe { &mut *(cx.widget_tree_ptr as *mut WidgetTreeState) }
    }
}

// ============================================================================
// CxWidgetExt: extension trait on Cx for widget tree operations
// ============================================================================

pub trait CxWidgetExt {
    fn widget_tree(&self) -> &WidgetTree;
    /// Inspect current branches eligible for interaction, including window focus.
    /// Call outside widget dispatch/draw, while the UI root is unborrowed;
    /// this does not use cached geometry or tree indices.
    /// Repeated queries for the same widget reuse one weak path, checking current
    /// eligibility and child membership at each ancestor. A new or changed path
    /// falls back to a live search.
    /// Warm queries enumerate only children along that path; worst-case searches
    /// remain linear in the active hierarchy.
    fn widget_is_active(&self, uid: WidgetUid) -> bool;
    /// Register an unborrowed, off-tree widget for uid and subtree lookups. The graph holds
    /// it weakly and excludes it from host searches. Already registered widgets are unchanged.
    fn widget_tree_insert_confined_root(&mut self, widget: &WidgetRef);
    fn widget_tree_mark_dirty(&mut self, uid: WidgetUid);
    fn widget_tree_insert_child(&mut self, parent_uid: WidgetUid, name: LiveId, widget: WidgetRef);
    fn widget_tree_insert_child_deep(
        &mut self,
        parent_uid: WidgetUid,
        name: LiveId,
        widget: WidgetRef,
    );
}

fn get_or_init_state(cx: &mut Cx) -> &mut WidgetTreeState {
    WidgetTreeState::get_or_init(cx)
}

fn widget_uid_paths_callback(cx: &Cx, uids: &[u64]) -> Vec<(u64, String, String)> {
    cx.widget_tree().uid_paths(cx, uids)
}

/// One row of the flattened widget hierarchy (`WidgetTree::flat_tree`).
#[derive(Clone, Debug)]
pub struct FlatTreeRow {
    pub uid: u64,
    pub name: String,
    pub ty: String,
    pub depth: u32,
    pub has_children: bool,
    /// The widget is an inspector (a `Tweaker`). False when its type could
    /// not be read, which is the case while it is borrowed.
    pub inspector: bool,
}

#[derive(Default)]
struct UiRoot {
    widget: WidgetWeakRef,
    // Cache a route, never visibility: every query validates the live path.
    active_path: RefCell<Vec<WidgetWeakRef>>,
}

#[cfg(test)]
pub(crate) fn ui_root_uid_for_test(cx: &Cx) -> Option<WidgetUid> {
    Some(cx.get_global_ref::<UiRoot>()?.widget.upgrade()?.widget_uid())
}

/// Forget the root a previous case on a pooled test context drew
/// (`test_cx`, which the family crates' tests use too).
pub(crate) fn reset_for_test(cx: &mut Cx) {
    // `set_global` keeps an existing global; this one must be replaced.
    *cx.global::<UiRoot>() = UiRoot::default();
}

fn cancel_scope_resolver(cx: &Cx, swipe_window: Option<WindowId>, candidate: &dyn Fn(u64) -> Option<u64>) -> Option<u64> {
    cx.get_global_ref::<UiRoot>()?.widget.upgrade()?.resolve_cancel_scope(swipe_window, candidate)
}

pub fn set_ui_root(cx: &mut Cx, ui: &WidgetRef) {
    let vm_id = current_splash_vm_id(cx);
    if vm_id != MAIN_SPLASH_VM_ID {
        error!("set_ui_root refused while isolate {:?} is installed", vm_id);
        return;
    }
    let state = get_or_init_state(cx);
    state.tree.set_root_widget(ui.clone());
    *cx.global::<UiRoot>() = UiRoot { widget: ui.downgrade(), ..Default::default() };
    cx.cancel_scope_resolver = Some(cancel_scope_resolver);
    cx.widget_uid_paths_callback = Some(widget_uid_paths_callback);
    crate::draw_times::register();
    cx.tweak_callback = Some(crate::design_data::callback);
    let root_uid = ui.widget_uid();
    update_global_ui_handle(cx, root_uid);
}

impl CxWidgetExt for Cx {
    fn widget_is_active(&self, uid: WidgetUid) -> bool {
        let Some(ui) = self.get_global_ref::<UiRoot>() else { return false; };
        let Some(root) = ui.widget.upgrade() else { return false; };
        let mut uncached = Vec::new();
        let mut cached = ui.active_path.try_borrow_mut().ok();
        let path = cached.as_deref_mut().unwrap_or(&mut uncached);
        if root.active_path_is_valid(uid, path) {
            return true;
        }
        path.clear();
        root.find_active_widget(uid, path)
    }

    fn widget_tree(&self) -> &WidgetTree {
        if self.widget_tree_ptr.is_null() {
            static EMPTY: std::sync::OnceLock<WidgetTree> = std::sync::OnceLock::new();
            return EMPTY.get_or_init(WidgetTree::default);
        }
        let state = unsafe { &*(self.widget_tree_ptr as *const WidgetTreeState) };
        &state.tree
    }

    fn widget_tree_insert_confined_root(&mut self, widget: &WidgetRef) {
        get_or_init_state(self).tree.insert_confined_root(widget);
    }

    fn widget_tree_mark_dirty(&mut self, uid: WidgetUid) {
        let state = get_or_init_state(self);
        state.tree.mark_dirty(uid);
    }

    fn widget_tree_insert_child(&mut self, parent_uid: WidgetUid, name: LiveId, widget: WidgetRef) {
        let state = get_or_init_state(self);
        state.tree.insert_child(parent_uid, name, widget);
    }

    fn widget_tree_insert_child_deep(
        &mut self,
        parent_uid: WidgetUid,
        name: LiveId,
        widget: WidgetRef,
    ) {
        let state = get_or_init_state(self);
        state.tree.insert_child_deep(parent_uid, name, widget);
    }
}

impl<'a, 'b> CxWidgetExt for Cx2d<'a, 'b> {
    fn widget_is_active(&self, uid: WidgetUid) -> bool {
        { let cx: &Cx = self; cx.widget_is_active(uid) }
    }

    fn widget_tree(&self) -> &WidgetTree {
        let cx: &Cx = self;
        if cx.widget_tree_ptr.is_null() {
            static EMPTY: std::sync::OnceLock<WidgetTree> = std::sync::OnceLock::new();
            return EMPTY.get_or_init(WidgetTree::default);
        }
        let state = unsafe { &*(cx.widget_tree_ptr as *const WidgetTreeState) };
        &state.tree
    }

    fn widget_tree_insert_confined_root(&mut self, widget: &WidgetRef) {
        get_or_init_state(self).tree.insert_confined_root(widget);
    }

    fn widget_tree_mark_dirty(&mut self, uid: WidgetUid) {
        let cx: &mut Cx = self;
        let state = get_or_init_state(cx);
        state.tree.mark_dirty(uid);
    }

    fn widget_tree_insert_child(&mut self, parent_uid: WidgetUid, name: LiveId, widget: WidgetRef) {
        let cx: &mut Cx = self;
        let state = get_or_init_state(cx);
        state.tree.insert_child(parent_uid, name, widget);
    }

    fn widget_tree_insert_child_deep(
        &mut self,
        parent_uid: WidgetUid,
        name: LiveId,
        widget: WidgetRef,
    ) {
        let cx: &mut Cx = self;
        let state = get_or_init_state(cx);
        state.tree.insert_child_deep(parent_uid, name, widget);
    }
}

impl<'a, 'b> CxWidgetExt for Cx3d<'a, 'b> {
    fn widget_is_active(&self, uid: WidgetUid) -> bool {
        { let cx: &Cx = self; cx.widget_is_active(uid) }
    }

    fn widget_tree(&self) -> &WidgetTree {
        let cx: &Cx = self;
        if cx.widget_tree_ptr.is_null() {
            static EMPTY: std::sync::OnceLock<WidgetTree> = std::sync::OnceLock::new();
            return EMPTY.get_or_init(WidgetTree::default);
        }
        let state = unsafe { &*(cx.widget_tree_ptr as *const WidgetTreeState) };
        &state.tree
    }

    fn widget_tree_insert_confined_root(&mut self, widget: &WidgetRef) {
        get_or_init_state(self).tree.insert_confined_root(widget);
    }

    fn widget_tree_mark_dirty(&mut self, uid: WidgetUid) {
        let cx: &mut Cx = self;
        let state = get_or_init_state(cx);
        state.tree.mark_dirty(uid);
    }

    fn widget_tree_insert_child(&mut self, parent_uid: WidgetUid, name: LiveId, widget: WidgetRef) {
        let cx: &mut Cx = self;
        let state = get_or_init_state(cx);
        state.tree.insert_child(parent_uid, name, widget);
    }

    fn widget_tree_insert_child_deep(
        &mut self,
        parent_uid: WidgetUid,
        name: LiveId,
        widget: WidgetRef,
    ) {
        let cx: &mut Cx = self;
        let state = get_or_init_state(cx);
        state.tree.insert_child_deep(parent_uid, name, widget);
    }
}

// ============================================================================
// Frames for some widgets alone (`Cx::new_next_frame_for`)
// ============================================================================

/// How a container hands on the frame event it's handling (`Cx::new_next_frame_for`): a
/// frame for some widgets alone goes down their branches of the tree, and the rest of it is
/// not walked. Containers ask with [`next_frame_branch`], then each child with
/// [`NextFrameBranch::reaches`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NextFrameBranch {
    /// Not a frame for some widgets alone: every child gets it, as any event.
    All,
    /// This container is above a target: only the children on a target's branch get it.
    Narrow,
    /// This container is a target, or inside one (handed the frame by a container that
    /// hands it to all its children): every child gets it.
    Inside,
    /// A frame for the app alone (`Cx::new_next_frame_app`): no widget gets it.
    Skip,
}

impl NextFrameBranch {
    /// Whether `child` gets the frame. A target among the children is noted as reached, so
    /// the platform does not send its frame again to every widget.
    #[inline]
    pub fn reaches(self, cx: &mut Cx, child: &WidgetRef) -> bool {
        match self {
            NextFrameBranch::All => true,
            NextFrameBranch::Skip => false,
            NextFrameBranch::Narrow | NextFrameBranch::Inside => {
                next_frame_reaches(cx, self == NextFrameBranch::Narrow, child.widget_uid())
            }
        }
    }
}

/// The branches of the tree the frame being dispatched goes down, worked out once per dispatch.
#[derive(Default)]
struct NextFrameRoute {
    /// `Cx::event_id` of the dispatch it was worked out for.
    event_id: u64,
    /// The frame goes to every widget: a target the widget tree can't place under its root
    /// (not in it yet, or in a tree of its own), so a narrowed walk could miss it.
    everyone: bool,
    /// The targets' ancestors, sorted.
    path: Vec<u64>,
    /// The targets, sorted.
    targets: Vec<u64>,
}

impl NextFrameRoute {
    fn resolve(&mut self, cx: &Cx, ne: &NextFrameEvent, event_id: u64) {
        self.event_id = event_id;
        self.everyone = false;
        self.path.clear();
        self.targets.clear();
        let Some(targets) = cx.next_frame_targets(ne) else {
            self.everyone = true;
            return;
        };
        self.targets.extend_from_slice(targets);
        let tree = cx.widget_tree();
        let root = tree.root_uid();
        for &target in &self.targets {
            // Up to the tree's root. Where an earlier target's climb passed, the rest is known.
            let climb = self.path.len();
            let mut uid = WidgetUid(target);
            while uid != root {
                let Some(parent) = tree.parent_of(uid) else {
                    self.everyone = true;
                    return;
                };
                if self.path[..climb].contains(&parent.0) {
                    break;
                }
                if parent.0 == target || self.path[climb..].contains(&parent.0) {
                    self.everyone = true;
                    return;
                }
                self.path.push(parent.0);
                uid = parent;
            }
        }
        self.path.sort_unstable();
        self.path.dedup();
        self.targets.sort_unstable();
        self.targets.dedup();
    }
}

/// How the widget `uid`, a container, hands on `event`; see [`NextFrameBranch`].
#[inline]
pub fn next_frame_branch(cx: &mut Cx, event: &Event, uid: WidgetUid) -> NextFrameBranch {
    let Event::NextFrame(ne) = event else {
        return NextFrameBranch::All;
    };
    if cx.next_frame_targets(ne).is_none() {
        return NextFrameBranch::All;
    }
    next_frame_branch_of_targeted(cx, ne, uid)
}

fn next_frame_branch_of_targeted(cx: &mut Cx, ne: &NextFrameEvent, uid: WidgetUid) -> NextFrameBranch {
    let event_id = cx.event_id();
    if cx.global::<NextFrameRoute>().event_id != event_id {
        let mut route = std::mem::take(cx.global::<NextFrameRoute>());
        route.resolve(cx, ne, event_id);
        if route.everyone {
            // Its targets get it with every other widget: none is missed, none sent again.
            for &target in &route.targets {
                cx.note_next_frame_reached(target);
            }
        }
        *cx.global::<NextFrameRoute>() = route;
    }
    let route = cx.global::<NextFrameRoute>();
    if route.everyone {
        NextFrameBranch::All
    } else if route.targets.is_empty() {
        NextFrameBranch::Skip
    } else if route.targets.binary_search(&uid.0).is_ok() {
        NextFrameBranch::Inside
    } else if route.path.binary_search(&uid.0).is_ok() {
        NextFrameBranch::Narrow
    } else {
        NextFrameBranch::Inside
    }
}

fn next_frame_reaches(cx: &mut Cx, narrow: bool, child: WidgetUid) -> bool {
    let route = cx.global::<NextFrameRoute>();
    if route.targets.binary_search(&child.0).is_ok() {
        cx.note_next_frame_reached(child.0);
        return true;
    }
    !narrow || route.path.binary_search(&child.0).is_ok()
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
#[path = "widget_tree_tests.rs"]
mod tests;
