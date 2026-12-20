pub mod attribution;
pub mod blob_guard;
pub mod blob_read;
pub mod clone;
mod bounded_read;
mod clock;
pub mod commit;
pub mod config;
pub mod diff;
pub mod error;
pub mod follow;
pub mod http_sync;
pub mod ignore;
pub mod index;
pub mod merge;
pub mod object;
pub mod pack;
pub mod reach;
pub mod refs;
pub mod repo;
pub mod oid {
    pub use makepad_git_oid::oid::*;
}
mod sha1 {
    pub use makepad_git_oid::Sha1;
}
#[doc(hidden)]
pub mod test_support;
pub mod text_clean;
pub mod track;
pub mod tree;
pub mod update;
pub mod worktree;
pub mod worktrees;

pub use blob_guard::{check_blob_sizes, check_range_blob_sizes, BlobSeverity, BlobSizeLimits, OversizedBlob};
pub use clone::{local_clone_depth1, CloneTimings};
pub use commit::{Commit, Signature};
pub use diff::{
    diff_blobs, diff_lines, diff_lines_bounded, diff_lines_with_limits, diff_trees,
    format_unified_diff, BoundedDiff, DiffLimits, DiffOp, Exhaustion, FileDiff, LineEnding,
    LineIndex, LineRecord, TreeChange, UnavailableHunk, BoundedTreeDiff, TreeChangeKind,
    TreeChangeRecord, TreeDiffCounters, TreeDiffExhaustion, TreeDiffLimits,
};
pub use error::GitError;
pub use http_sync::{
    apply_pack_and_checkout, build_info_refs_request, build_ls_refs_head_request,
    build_upload_pack_request, build_upload_pack_request_with_options, build_v2_fetch_request,
    extract_pack_from_response, import_thin_pack_as_overlay, parse_info_refs_response,
    parse_ls_refs_head_response, parse_negotiation, GitHttpMethod, GitHttpRequest, GitHttpResponse,
    HttpSyncHooks, HttpSyncReport, Negotiation, NoopHttpSyncHooks, RemoteHead, UploadPackOptions,
};
pub use pack::{
    apply_delta_bytes, build_pack_and_index, build_pack_index_v2, make_delta_bytes,
    verify_and_index_thin_pack, BuiltPack, PackBuildOptions, PackInputObject, VerifiedOverlayPack,
};
pub use index::{Index, IndexEntry};
pub use merge::{find_merge_base, merge3_text, merge_trees, MergeResult, TreeMergeEntry};
pub use object::{Object, ObjectKind};
pub use oid::ObjectId;
/// Incremental SHA-1 for streaming canonical object content.
pub use sha1::Sha1;
pub use reach::{is_ancestor, merge_bases, Range, Reach};
pub use refs::{Ref, RefTarget};
pub use repo::{repository_paths, resolve_commondir, resolve_gitfile, FirstParents, Repository, RepositoryPaths};
pub use track::{advance_active, boot_slot, fetch_tracked, stage_slot, Slot, Slots, TrackedRef};
pub use tree::{Tree, TreeEntry};
pub use update::{
    classify_trees, classify_update, subtree_oid, UpdateBoundary, UpdateClassification, UpdateKind,
};
pub use worktree::{
    checkout_tree, compute_status, compute_status_for_path_with_options,
    compute_status_for_path_worktree_only_with_options, compute_status_with_options,
    compute_status_worktree_only, compute_status_worktree_only_with_options, flatten_tree,
    hash_file_blob, index_entry_from_metadata, stage_file, unstage_file, write_worktree_file,
    FileStatus, PathStatus, Status, StatusEntry, StatusOptions,
};
pub use worktrees::{LinkedWorktree, WorktreeBranch};

pub mod memory;
