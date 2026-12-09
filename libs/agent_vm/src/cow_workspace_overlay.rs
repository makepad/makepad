//! Convert a guest overlay review to the same conditional changes used for disk sandboxes.
use super::gate::{Action, Change, Expected, Review, Source};
use super::*;
use makepad_os_arm64_softvm::{CowOverlayFs, MountedWorkspace, OverlayDiffEntry};
use makepad_os_arm64_softvm_accel::ReadOnlyVfs;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OverlayApplyEntry {
    pub entry: OverlayDiffEntry,
    pub risk: ApplyRisk,
    /// Set only after the user separately approves execution risk for this path.
    pub exec_approved: bool,
}

impl OverlayApplyEntry {
    pub fn path(&self) -> &Path { overlay_path(&self.entry) }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OverlayDiffSummary {
    pub entries: Vec<OverlayApplyEntry>,
}

fn overlay_path(e: &OverlayDiffEntry) -> &Path { Path::new(guest_path(e)) }

pub(super) fn guest_path(e: &OverlayDiffEntry) -> &str {
    use OverlayDiffEntry::*;
    match e {
        AddedFile { path, .. } | ModifiedFile { path, .. } | DeletedFile { path, .. }
        | ModeChanged { path, .. } | AddedDir { path, .. } | DeletedDir { path }
        | AddedSymlink { path, .. } | ModifiedSymlink { path, .. } | DeletedSymlink { path, .. } => path,
    }
}

pub(crate) fn review_overlay_entries(diff: Vec<OverlayDiffEntry>) -> OverlayDiffSummary {
    let entries = diff.into_iter().map(|entry| {
        let risk = change(&entry).risk(overlay_path(&entry));
        OverlayApplyEntry { entry, risk, exec_approved: false }
    }).collect();
    OverlayDiffSummary { entries }
}

pub fn adapt_overlay_diff(overlay: &mut CowOverlayFs) -> Result<OverlayDiffSummary, i32> {
    overlay.diff().map(review_overlay_entries)
}

pub fn apply_overlay_diff(host_root: &Path, overlay: &mut CowOverlayFs, approved: &[OverlayApplyEntry])
    -> Result<ApplyReport, WorkspaceError> {
    let path = validate_workspace_root(host_root, home_dir().as_deref())?;
    let root = Directory::pin(&path)?;
    let current = overlay.diff();
    root.verify_location(&fs::canonicalize(host_root)?)?;
    apply_review(&root, overlay, approved, current, gate::NATIVE_MODES)
}

pub(crate) fn apply_mounted_diff(host_root: &WorkspaceRoot, workspace: &mut MountedWorkspace<'_>, approved: &[OverlayApplyEntry])
    -> Result<ApplyReport, WorkspaceError> {
    let current = workspace.diff();
    apply_review(host_root, workspace, approved, current, gate::NATIVE_MODES)
}

pub(super) fn apply_review(root: &Directory, overlay: &mut dyn ReadOnlyVfs, approved: &[OverlayApplyEntry],
    current: Result<Vec<OverlayDiffEntry>, i32>, native_modes: bool) -> Result<ApplyReport, WorkspaceError> {
    // The base provider may refuse the fresh diff if a host file changed after
    // review. No caller-supplied base digest substitutes for a failed read.
    let live = current.map(|entries| {
        let mut by_path: BTreeMap<PathBuf, Vec<OverlayDiffEntry>> = BTreeMap::new();
        for entry in entries {
            by_path.entry(overlay_path(&entry).to_owned()).or_default().push(entry);
        }
        by_path
    });
    let requests = approved.iter().map(Review::Overlay);
    gate::apply(root, Source::Overlay { vfs: overlay, live }, requests, &[], native_modes)
}

pub(super) fn change(entry: &OverlayDiffEntry) -> Change {
    use OverlayDiffEntry::*;
    let (base, action) = match entry {
        AddedFile { mode, size, sha256, .. } => (
            Expected::Absent, Action::File { mode: Some(*mode), size: *size, digest: *sha256, disk: false }),
        ModifiedFile { mode, base_mode, size, base_sha256, sha256, .. } => (
            Expected::File(*base_sha256, Some(*base_mode)),
            Action::File { mode: Some(*mode), size: *size, digest: *sha256, disk: false }),
        DeletedFile { base_sha256, .. } => (Expected::File(*base_sha256, None), Action::Delete),
        AddedDir { mode, .. } => (Expected::Absent, Action::Directory(*mode)),
        DeletedDir { .. } => (Expected::Directory(None), Action::Delete),
        ModeChanged { base_mode, mode, sha256, .. } => {
            let base = if *sha256 == [0; 32] { Expected::Directory(Some(*base_mode)) }
                else { Expected::File(*sha256, Some(*base_mode)) };
            (base, Action::Mode(*mode))
        }
        AddedSymlink { target, .. } => (Expected::Absent, Action::Link(target.into())),
        ModifiedSymlink { base_target, target, .. } => (Expected::Link(base_target.into()), Action::Link(target.into())),
        DeletedSymlink { base_target, .. } => (Expected::Link(base_target.into()), Action::Delete),
    };
    Change { base, action }
}
