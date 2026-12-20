//! Copy-on-write overlay workspaces: fork a table, mutate it, verify the changes, then commit
//! or discard them, without ever deep-copying the table.
//!
//! An [`OverlayTree`] maps `u64` keys (page or entry indices) to `u64` values (page frames,
//! extents or entry handles). It is a persistent treap of 32-byte nodes behind `Arc`s, ordered
//! by key and heap-ordered by a fixed hash of the key, so its shape depends only on its key set.
//!
//! - [`OverlayTree::fork`] clones one pointer.
//! - A [`ForkHandle`] write copies only the O(log n) nodes on its search path and shares every
//!   other subtree with its parent and its sibling forks.
//! - [`ForkHandle::diff`] skips the subtrees a workspace still shares with its base, so
//!   verifying a workspace costs what it changed, not what it holds.
//! - [`ForkHandle::commit`] swaps the root in O(1) when the tree has not moved since the fork,
//!   and otherwise replays the workspace's changes when they touch no key the tree changed.
//! - Dropping a workspace frees only the nodes nobody else shares.
//!
//! Trees and forks are `Send + Sync`, so a speculative workspace can move to another CPU.
#![forbid(unsafe_code)]

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cmp::Ordering;
use core::fmt;

type Link = Option<Arc<Node>>;

/// One entry. Nodes are immutable once shared; a write builds new ones along its path.
///
/// Drop is the default recursive one: it recurses only through nodes no other tree shares, and
/// never deeper than the treap, which hashed priorities keep at O(log n) expected for any
/// kernel-chosen key set.
struct Node {
    key: u64,
    value: u64,
    left: Link,
    right: Link,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::size_of::<Node>() == 32);

/// A key's treap priority: splitmix64, a bijection, so distinct keys never tie and a tree's
/// shape depends only on its key set, never on the order its keys arrived in.
const fn priority(key: u64) -> u64 {
    let mut z = key.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn node(key: u64, value: u64, left: Link, right: Link, written: &mut u64) -> Arc<Node> {
    *written += 1;
    Arc::new(Node { key, value, left, right })
}

fn link_eq(a: &Link, b: &Link) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        _ => false,
    }
}

fn get(mut link: &Link, key: u64) -> Option<u64> {
    while let Some(n) = link {
        if key == n.key {
            return Some(n.value);
        }
        link = if key < n.key { &n.left } else { &n.right };
    }
    None
}

/// `link` with `key` set to `value`, and the value it replaced.
fn insert(link: &Link, key: u64, value: u64, written: &mut u64) -> (Arc<Node>, Option<u64>) {
    let Some(n) = link else {
        return (node(key, value, None, None, written), None);
    };
    if key == n.key {
        return (node(key, value, n.left.clone(), n.right.clone(), written), Some(n.value));
    }
    if priority(n.key) < priority(key) {
        // `key` outranks this whole subtree, so it is absent from it and becomes its root.
        let (left, right) = split(link, key, written);
        return (node(key, value, left, right, written), None);
    }
    if key < n.key {
        let (left, old) = insert(&n.left, key, value, written);
        (node(n.key, n.value, Some(left), n.right.clone(), written), old)
    } else {
        let (right, old) = insert(&n.right, key, value, written);
        (node(n.key, n.value, n.left.clone(), Some(right), written), old)
    }
}

/// The keys below `key` and the keys above it; `key` itself is absent.
fn split(link: &Link, key: u64, written: &mut u64) -> (Link, Link) {
    let Some(n) = link else {
        return (None, None);
    };
    if n.key < key {
        let (mid, right) = split(&n.right, key, written);
        (Some(node(n.key, n.value, n.left.clone(), mid, written)), right)
    } else {
        let (left, mid) = split(&n.left, key, written);
        (left, Some(node(n.key, n.value, mid, n.right.clone(), written)))
    }
}

/// `link` without `key`, and the value it held; `None` when `key` is absent.
fn remove(link: &Link, key: u64, written: &mut u64) -> Option<(Link, u64)> {
    let n = link.as_ref()?;
    if key == n.key {
        return Some((merge(&n.left, &n.right, written), n.value));
    }
    if key < n.key {
        let (left, old) = remove(&n.left, key, written)?;
        Some((Some(node(n.key, n.value, left, n.right.clone(), written)), old))
    } else {
        let (right, old) = remove(&n.right, key, written)?;
        Some((Some(node(n.key, n.value, n.left.clone(), right, written)), old))
    }
}

/// Joins two treaps whose keys are all ordered `left < right`.
fn merge(left: &Link, right: &Link, written: &mut u64) -> Link {
    match (left, right) {
        (None, _) => right.clone(),
        (_, None) => left.clone(),
        (Some(l), Some(r)) if priority(l.key) > priority(r.key) => {
            let joined = merge(&l.right, right, written);
            Some(node(l.key, l.value, l.left.clone(), joined, written))
        }
        (Some(_), Some(r)) => {
            let joined = merge(left, &r.left, written);
            Some(node(r.key, r.value, joined, r.right.clone(), written))
        }
    }
}

fn height(link: &Link) -> usize {
    link.as_ref().map_or(0, |n| 1 + height(&n.left).max(height(&n.right)))
}

/// Whether `node` is the very node `base` holds for its key: then its whole subtree is shared.
fn holds(mut link: &Link, node: &Arc<Node>) -> bool {
    while let Some(n) = link {
        if n.key == node.key {
            return Arc::ptr_eq(n, node);
        }
        link = if node.key < n.key { &n.left } else { &n.right };
    }
    false
}

fn count_private(link: &Link, base: &Link) -> usize {
    match link {
        Some(n) if !holds(base, n) => 1 + count_private(&n.left, base) + count_private(&n.right, base),
        _ => 0,
    }
}

/// An open key interval: the part of a subtree a diff is looking at.
#[derive(Clone, Copy)]
struct Range {
    lo: Option<u64>,
    hi: Option<u64>,
}

impl Range {
    const ALL: Self = Self { lo: None, hi: None };

    fn below(&self, key: u64) -> bool {
        self.lo.is_some_and(|lo| key <= lo)
    }

    fn above(&self, key: u64) -> bool {
        self.hi.is_some_and(|hi| key >= hi)
    }

    fn left_of(self, key: u64) -> Self {
        Self { hi: Some(key), ..self }
    }

    fn right_of(self, key: u64) -> Self {
        Self { lo: Some(key), ..self }
    }
}

/// The highest-priority node of `link` inside `range`: the root of that slice of the treap.
fn view(mut link: &Link, range: Range) -> Option<&Arc<Node>> {
    while let Some(n) = link {
        if range.below(n.key) {
            link = &n.right;
        } else if range.above(n.key) {
            link = &n.left;
        } else {
            return Some(n);
        }
    }
    None
}

/// Every node of `link` inside `range`, in key order.
fn walk(link: &Link, range: Range, f: &mut impl FnMut(&Node)) {
    let Some(n) = view(link, range) else {
        return;
    };
    walk(&n.left, range.left_of(n.key), f);
    f(&**n);
    walk(&n.right, range.right_of(n.key), f);
}

/// The changes from `a` to `b` inside `range`, in key order. Subtrees both still share are
/// skipped by pointer, so the walk costs what changed times the depth.
fn diff(a: &Link, b: &Link, range: Range, f: &mut impl FnMut(Change)) {
    match (view(a, range), view(b, range)) {
        (None, None) => {}
        (Some(x), Some(y)) if Arc::ptr_eq(x, y) => {}
        (None, Some(_)) => walk(b, range, &mut |n: &Node| f(Change::Inserted { key: n.key, value: n.value })),
        (Some(_), None) => walk(a, range, &mut |n: &Node| f(Change::Removed { key: n.key, old: n.value })),
        (Some(x), Some(y)) if x.key == y.key => {
            diff(&x.left, &y.left, range.left_of(x.key), f);
            if x.value != y.value {
                f(Change::Updated { key: x.key, old: x.value, new: y.value });
            }
            diff(&x.right, &y.right, range.right_of(x.key), f);
        }
        (Some(x), Some(y)) if priority(y.key) > priority(x.key) => {
            // `y` outranks everything `a` holds in this range, so its key is new.
            diff(a, &y.left, range.left_of(y.key), f);
            f(Change::Inserted { key: y.key, value: y.value });
            diff(a, &y.right, range.right_of(y.key), f);
        }
        (Some(x), Some(_)) => {
            // `x` outranks everything `b` holds in this range, so its key is gone.
            diff(&x.left, b, range.left_of(x.key), f);
            f(Change::Removed { key: x.key, old: x.value });
            diff(&x.right, b, range.right_of(x.key), f);
        }
    }
}

/// One key's change between a workspace's base and the workspace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    Inserted { key: u64, value: u64 },
    Updated { key: u64, old: u64, new: u64 },
    Removed { key: u64, old: u64 },
}

impl Change {
    pub const fn key(&self) -> u64 {
        match *self {
            Self::Inserted { key, .. } | Self::Updated { key, .. } | Self::Removed { key, .. } => key,
        }
    }
}

/// What a workspace has cost so far.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ForkStats {
    /// Nodes this workspace allocated: path copies, never whole subtrees.
    pub nodes_written: u64,
    /// Inserts and removes that changed the contents.
    pub writes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommitStats {
    /// The tree had not moved since the fork: its root was swapped in O(1).
    pub fast_path: bool,
    /// Changes replayed onto a tree that had moved; zero on the fast path.
    pub replayed: usize,
    /// Nodes the replay wrote into the tree; zero on the fast path.
    pub nodes_written: u64,
    /// The tree's version after the commit.
    pub version: u64,
}

/// The workspace and the tree both changed some keys since the fork. Nothing was applied and
/// the workspace is gone; fork again and replay to retry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommitConflict {
    /// The smallest key both changed.
    pub first_key: u64,
    /// How many keys both changed.
    pub keys: usize,
}

/// A committed workspace. Cloning it takes an O(1) snapshot.
#[derive(Clone, Default)]
pub struct OverlayTree {
    root: Link,
    len: usize,
    version: u64,
}

impl fmt::Debug for OverlayTree {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OverlayTree").field("len", &self.len).field("version", &self.version).finish()
    }
}

impl OverlayTree {
    pub const fn new() -> Self {
        Self { root: None, len: 0, version: 0 }
    }

    pub fn get(&self, key: u64) -> Option<u64> {
        get(&self.root, key)
    }

    pub const fn len(&self) -> usize {
        self.len
    }

    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// How many commits this tree has taken.
    pub const fn version(&self) -> u64 {
        self.version
    }

    /// Nodes on the longest root-to-leaf path.
    pub fn height(&self) -> usize {
        height(&self.root)
    }

    /// A workspace over this tree's current contents: one pointer clone, nothing copied.
    pub fn fork(&self) -> ForkHandle {
        ForkHandle {
            tree: Self { root: self.root.clone(), len: self.len, version: self.version },
            base: self.root.clone(),
            base_version: self.version,
            stats: ForkStats::default(),
        }
    }

    /// Every entry in key order.
    pub fn for_each(&self, mut f: impl FnMut(u64, u64)) {
        walk(&self.root, Range::ALL, &mut |n: &Node| f(n.key, n.value));
    }

    pub fn iter(&self) -> Iter<'_> {
        let mut iter = Iter { stack: Vec::new() };
        iter.push_left(&self.root);
        iter
    }

    fn set(&mut self, key: u64, value: u64, written: &mut u64) -> Option<u64> {
        if get(&self.root, key) == Some(value) {
            return Some(value);
        }
        let (root, old) = insert(&self.root, key, value, written);
        self.root = Some(root);
        if old.is_none() {
            self.len += 1;
        }
        old
    }

    fn unset(&mut self, key: u64, written: &mut u64) -> Option<u64> {
        let (root, old) = remove(&self.root, key, written)?;
        self.root = root;
        self.len -= 1;
        Some(old)
    }

    fn apply(&mut self, change: Change, written: &mut u64) {
        match change {
            Change::Inserted { key, value } | Change::Updated { key, new: value, .. } => {
                self.set(key, value, written);
            }
            Change::Removed { key, .. } => {
                self.unset(key, written);
            }
        }
    }
}

/// Entries of an [`OverlayTree`] in key order.
pub struct Iter<'a> {
    stack: Vec<&'a Node>,
}

impl<'a> Iter<'a> {
    fn push_left(&mut self, mut link: &'a Link) {
        while let Some(n) = link {
            self.stack.push(&**n);
            link = &n.left;
        }
    }
}

impl Iterator for Iter<'_> {
    type Item = (u64, u64);

    fn next(&mut self) -> Option<(u64, u64)> {
        let n = self.stack.pop()?;
        self.push_left(&n.right);
        Some((n.key, n.value))
    }
}

/// A speculative workspace forked from an [`OverlayTree`] or from another workspace.
pub struct ForkHandle {
    tree: OverlayTree,
    base: Link,
    base_version: u64,
    stats: ForkStats,
}

impl fmt::Debug for ForkHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ForkHandle")
            .field("len", &self.tree.len)
            .field("base_version", &self.base_version)
            .field("stats", &self.stats)
            .finish()
    }
}

impl ForkHandle {
    pub fn get(&self, key: u64) -> Option<u64> {
        self.tree.get(key)
    }

    pub const fn len(&self) -> usize {
        self.tree.len
    }

    pub const fn is_empty(&self) -> bool {
        self.tree.len == 0
    }

    /// The workspace's current contents, for reading and iterating.
    pub const fn tree(&self) -> &OverlayTree {
        &self.tree
    }

    /// The version of the tree this workspace was forked from.
    pub const fn base_version(&self) -> u64 {
        self.base_version
    }

    pub const fn stats(&self) -> ForkStats {
        self.stats
    }

    /// Sets `key`, copying only its search path; returns the value it replaced. Writing the
    /// value a key already holds copies nothing.
    pub fn insert(&mut self, key: u64, value: u64) -> Option<u64> {
        let before = self.stats.nodes_written;
        let old = self.tree.set(key, value, &mut self.stats.nodes_written);
        if self.stats.nodes_written != before {
            self.stats.writes += 1;
        }
        old
    }

    /// Removes `key`, copying only its search path; returns the value it held.
    pub fn remove(&mut self, key: u64) -> Option<u64> {
        let old = self.tree.unset(key, &mut self.stats.nodes_written);
        if old.is_some() {
            self.stats.writes += 1;
        }
        old
    }

    /// A nested workspace over this one's current contents.
    pub fn fork(&self) -> ForkHandle {
        self.tree.fork()
    }

    /// Every change since the fork, in key order, skipping subtrees still shared with the base.
    pub fn diff(&self, mut f: impl FnMut(Change)) {
        diff(&self.base, &self.tree.root, Range::ALL, &mut f);
    }

    /// Nodes only this workspace holds: everything else is shared with its base.
    pub fn private_nodes(&self) -> usize {
        count_private(&self.tree.root, &self.base)
    }

    /// Nodes this workspace shares with its base instead of copying.
    pub fn shared_nodes(&self) -> usize {
        self.tree.len - self.private_nodes()
    }

    /// Publishes the workspace into `into`. When `into` still holds the fork's base, its root
    /// is swapped in O(1). Otherwise the workspace's changes are replayed onto it, provided
    /// none of their keys changed in `into` since the fork.
    pub fn commit(self, into: &mut OverlayTree) -> Result<CommitStats, CommitConflict> {
        let Self { tree, base, .. } = self;
        if link_eq(&into.root, &base) {
            into.root = tree.root;
            into.len = tree.len;
            into.version += 1;
            return Ok(CommitStats { fast_path: true, replayed: 0, nodes_written: 0, version: into.version });
        }
        let mut ours: Vec<Change> = Vec::new();
        diff(&base, &tree.root, Range::ALL, &mut |change: Change| ours.push(change));
        let mut theirs: Vec<u64> = Vec::new();
        diff(&base, &into.root, Range::ALL, &mut |change: Change| theirs.push(change.key()));
        // Both lists are in key order: one merge pass finds the keys both sides changed.
        let (mut first_key, mut keys) = (None, 0);
        let (mut i, mut j) = (0, 0);
        while i < ours.len() && j < theirs.len() {
            match ours[i].key().cmp(&theirs[j]) {
                Ordering::Less => i += 1,
                Ordering::Greater => j += 1,
                Ordering::Equal => {
                    if first_key.is_none() {
                        first_key = Some(theirs[j]);
                    }
                    keys += 1;
                    i += 1;
                    j += 1;
                }
            }
        }
        if let Some(first_key) = first_key {
            return Err(CommitConflict { first_key, keys });
        }
        let mut nodes_written = 0;
        for &change in &ours {
            into.apply(change, &mut nodes_written);
        }
        into.version += 1;
        Ok(CommitStats { fast_path: false, replayed: ours.len(), nodes_written, version: into.version })
    }

    /// Publishes a nested workspace into the workspace it was forked from.
    pub fn commit_into(self, parent: &mut ForkHandle) -> Result<CommitStats, CommitConflict> {
        let own = self.stats;
        let stats = self.commit(&mut parent.tree)?;
        parent.stats.nodes_written += own.nodes_written + stats.nodes_written;
        parent.stats.writes += own.writes;
        Ok(stats)
    }

    /// Drops the workspace; only the nodes it alone holds are freed.
    pub fn discard(self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn tree_of(keys: impl IntoIterator<Item = u64>) -> OverlayTree {
        let mut tree = OverlayTree::new();
        let mut fork = tree.fork();
        for key in keys {
            fork.insert(key, key * 3);
        }
        fork.commit(&mut tree).unwrap();
        tree
    }

    fn contents(tree: &OverlayTree) -> Vec<(u64, u64)> {
        tree.iter().collect()
    }

    /// Keys in pre-order: equal lists mean equal shapes.
    fn shape(link: &Link, out: &mut Vec<u64>) {
        if let Some(n) = link {
            out.push(n.key);
            shape(&n.left, out);
            shape(&n.right, out);
        }
    }

    /// Checks search order and heap order; returns the node count.
    fn check(link: &Link, range: Range) -> usize {
        let Some(n) = link else {
            return 0;
        };
        assert!(!range.below(n.key) && !range.above(n.key), "search order at {}", n.key);
        for child in [&n.left, &n.right].into_iter().flatten() {
            assert!(priority(child.key) < priority(n.key), "heap order at {}", n.key);
        }
        1 + check(&n.left, range.left_of(n.key)) + check(&n.right, range.right_of(n.key))
    }

    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            self.0 >> 33
        }
    }

    #[test]
    fn shape_depends_only_on_the_key_set() {
        let ascending = tree_of(0..300);
        let descending = tree_of((0..300).rev());
        let mut rng = Lcg(7);
        let mut keys: Vec<u64> = (0..300).collect();
        for i in (1..keys.len()).rev() {
            keys.swap(i, (rng.next() % (i as u64 + 1)) as usize);
        }
        let shuffled = tree_of(keys.iter().copied());
        let mut shrunk = tree_of(0..600);
        let mut fork = shrunk.fork();
        for key in 300..600 {
            assert_eq!(fork.remove(key), Some(key * 3));
        }
        fork.commit(&mut shrunk).unwrap();

        let mut want = Vec::new();
        shape(&ascending.root, &mut want);
        assert_eq!(check(&ascending.root, Range::ALL), 300);
        for tree in [&descending, &shuffled, &shrunk] {
            let mut got = Vec::new();
            shape(&tree.root, &mut got);
            assert_eq!(got, want, "one key set, one shape");
            assert_eq!(check(&tree.root, Range::ALL), 300);
        }
        assert_eq!(contents(&shuffled), (0..300).map(|k| (k, k * 3)).collect::<Vec<_>>());
    }

    #[test]
    fn forks_are_one_pointer_and_isolated() {
        fn send_sync<T: Send + Sync>() {}
        send_sync::<OverlayTree>();
        send_sync::<ForkHandle>();

        let tree = tree_of(0..1000);
        let (mut a, mut b) = (tree.fork(), tree.fork());
        assert_eq!((a.stats(), a.private_nodes(), a.shared_nodes()), (ForkStats::default(), 0, 1000));
        assert!(link_eq(&a.tree.root, &tree.root) && a.base_version() == tree.version());
        assert_eq!(a.insert(5, 99), Some(15));
        assert_eq!(b.remove(5), Some(15));
        assert_eq!(b.insert(5000, 1), None);
        assert_eq!((tree.get(5), a.get(5), b.get(5)), (Some(15), Some(99), None));
        assert_eq!((tree.get(5000), a.get(5000), b.get(5000)), (None, None, Some(1)));
        assert_eq!((tree.len(), a.len(), b.len()), (1000, 1000, 1000));
        assert_eq!(check(&tree.root, Range::ALL), 1000);

        // Writing what a key already holds, or removing an absent key, copies nothing.
        let before = a.stats();
        assert_eq!(before.writes, 1);
        assert_eq!(a.insert(5, 99), Some(99));
        assert_eq!(a.remove(123_456), None);
        assert_eq!(a.stats(), before);
    }

    #[test]
    fn one_write_copies_only_its_search_path() {
        let tree = tree_of(0..10_000);
        let height = tree.height();
        assert!(height < 64, "hashed priorities keep the treap shallow: {height}");

        let mut update = tree.fork();
        update.insert(4_321, 7);
        let written = update.stats().nodes_written as usize;
        assert!(written <= height, "an update copies one path: {written} > {height}");
        assert_eq!((update.private_nodes(), update.shared_nodes()), (written, 10_000 - written));

        let mut grow = tree.fork();
        grow.insert(20_001, 7);
        let written = grow.stats().nodes_written as usize;
        assert!(written <= height + 1 && written <= 64, "an insert copies one path and splits along it: {written}");
        assert_eq!((grow.private_nodes(), grow.shared_nodes()), (written, 10_001 - written));

        let mut shrink = tree.fork();
        shrink.remove(77);
        let written = shrink.stats().nodes_written as usize;
        assert!(written <= 2 * height, "a remove copies one path and merges below it: {written}");
        assert_eq!((shrink.private_nodes(), shrink.shared_nodes()), (written, 9_999 - written));
        assert_eq!(tree.get(77), Some(231));
    }

    #[test]
    fn diff_reports_exactly_what_changed() {
        let tree = tree_of(0..1000);
        let mut fork = tree.fork();
        fork.insert(2000, 1);
        fork.insert(10, 11);
        fork.remove(20);
        fork.insert(3000, 1);
        fork.remove(3000);
        fork.insert(30, 90);
        fork.insert(40, 7);
        fork.insert(40, 120);
        let mut changes = Vec::new();
        fork.diff(|change| changes.push(change));
        assert_eq!(changes, [
            Change::Updated { key: 10, old: 30, new: 11 },
            Change::Removed { key: 20, old: 60 },
            Change::Inserted { key: 2000, value: 1 },
        ], "inserted-then-removed, rewritten and restored keys are no change");
        let mut nothing = 0;
        tree.fork().diff(|_| nothing += 1);
        assert_eq!(nothing, 0);
    }

    #[test]
    fn an_unmoved_tree_takes_the_workspace_by_swapping_its_root() {
        let mut tree = tree_of(0..100);
        assert_eq!(tree.version(), 1);
        let mut fork = tree.fork();
        fork.insert(500, 1);
        fork.remove(0);
        let root = fork.tree.root.clone();
        assert_eq!(fork.commit(&mut tree), Ok(CommitStats { fast_path: true, replayed: 0, nodes_written: 0, version: 2 }));
        assert!(link_eq(&tree.root, &root));
        assert_eq!((tree.get(500), tree.get(0), tree.len()), (Some(1), None, 100));
    }

    #[test]
    fn disjoint_workspaces_merge_three_way() {
        let mut tree = tree_of(0..1000);
        let (mut a, mut b) = (tree.fork(), tree.fork());
        a.insert(1, 100);
        a.insert(5000, 5);
        b.insert(2, 200);
        b.remove(700);
        b.insert(6000, 6);
        assert!(a.commit(&mut tree).unwrap().fast_path);
        let stats = b.commit(&mut tree).unwrap();
        assert_eq!((stats.fast_path, stats.replayed, stats.version), (false, 3, 3));
        assert!(stats.nodes_written > 0);
        let mut want: BTreeMap<u64, u64> = (0..1000).map(|k| (k, k * 3)).collect();
        want.insert(1, 100);
        want.insert(5000, 5);
        want.insert(2, 200);
        want.remove(&700);
        want.insert(6000, 6);
        assert_eq!(contents(&tree), want.into_iter().collect::<Vec<_>>());
        assert_eq!(check(&tree.root, Range::ALL), tree.len());
    }

    #[test]
    fn overlapping_workspaces_are_refused_with_the_first_key() {
        let mut tree = tree_of(0..100);
        let (mut a, mut b) = (tree.fork(), tree.fork());
        a.insert(7, 1);
        a.remove(9);
        b.insert(9, 2);
        b.insert(11, 3);
        b.remove(7);
        a.commit(&mut tree).unwrap();
        let after_a = contents(&tree);
        assert_eq!(b.commit(&mut tree), Err(CommitConflict { first_key: 7, keys: 2 }));
        assert_eq!((contents(&tree), tree.version()), (after_a, 2), "a refused commit applies nothing");
    }

    #[test]
    fn nested_workspaces_commit_up_the_chain() {
        let mut tree = tree_of(0..100);
        let mut outer = tree.fork();
        outer.insert(1, 10);
        let (mut inner, mut sibling) = (outer.fork(), outer.fork());
        inner.insert(2, 20);
        sibling.insert(3, 30);
        assert_eq!(outer.get(2), Some(6), "the inner write is invisible until it commits");
        assert!(inner.commit_into(&mut outer).unwrap().fast_path);
        assert!(!sibling.commit_into(&mut outer).unwrap().fast_path, "the outer workspace moved");
        assert_eq!((outer.get(1), outer.get(2), outer.get(3)), (Some(10), Some(20), Some(30)));
        assert_eq!(tree.get(2), Some(6), "nothing reaches the tree before the outer commit");
        assert_eq!(outer.stats().writes, 3);
        let mut changed = Vec::new();
        outer.diff(|change| changed.push(change.key()));
        assert_eq!(changed, [1, 2, 3]);
        assert!(outer.commit(&mut tree).unwrap().fast_path);
        assert_eq!((tree.get(1), tree.get(2), tree.get(3)), (Some(10), Some(20), Some(30)));
    }

    #[test]
    fn discarding_frees_only_the_workspace() {
        let tree = tree_of(0..1000);
        let mut fork = tree.fork();
        for key in 0..200 {
            fork.insert(key, 1);
        }
        for key in 500..600 {
            fork.remove(key);
        }
        let own = Arc::downgrade(fork.tree.root.as_ref().unwrap());
        let root = tree.root.as_ref().unwrap();
        assert_eq!(Arc::strong_count(root), 2, "the tree and the fork's base");
        fork.discard();
        assert!(own.upgrade().is_none(), "the workspace's own nodes are freed");
        assert_eq!(Arc::strong_count(root), 1);
        assert_eq!((contents(&tree), tree.version()), ((0..1000).map(|k| (k, k * 3)).collect::<Vec<_>>(), 1));
    }

    #[test]
    fn random_workspaces_match_a_btreemap() {
        let mut rng = Lcg(0x5eed);
        let mut tree = OverlayTree::new();
        let mut model = BTreeMap::new();
        for round in 0..40 {
            let mut fork = tree.fork();
            let mut staged = model.clone();
            for _ in 0..100 {
                let key = rng.next() % 512;
                if rng.next() % 3 == 0 {
                    assert_eq!(fork.remove(key), staged.remove(&key));
                } else {
                    let value = rng.next();
                    assert_eq!(fork.insert(key, value), staged.insert(key, value));
                }
                assert_eq!(fork.get(key), staged.get(&key).copied());
            }
            assert_eq!(fork.len(), staged.len());
            // The diff replayed on the old contents gives the new ones.
            let mut replay = model.clone();
            fork.diff(|change| match change {
                Change::Inserted { key, value } => assert_eq!(replay.insert(key, value), None),
                Change::Updated { key, old, new } => assert_eq!(replay.insert(key, new), Some(old)),
                Change::Removed { key, old } => assert_eq!(replay.remove(&key), Some(old)),
            });
            assert_eq!(replay, staged);
            if round % 4 == 3 {
                fork.discard();
                continue;
            }
            fork.commit(&mut tree).unwrap();
            model = staged;
            let want: Vec<(u64, u64)> = model.iter().map(|(&k, &v)| (k, v)).collect();
            let mut walked = Vec::new();
            tree.for_each(|k, v| walked.push((k, v)));
            assert_eq!((contents(&tree), walked), (want.clone(), want));
            assert_eq!((check(&tree.root, Range::ALL), tree.len()), (model.len(), model.len()));
        }
    }
}
