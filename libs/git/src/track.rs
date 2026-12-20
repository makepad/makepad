//! The one remote branch a Makepad OS node follows, and the commit each of its boot slots runs.
//!
//! A node keeps no history: every fetch takes the remote's tip at depth one, as a delta against
//! the commits the node already pins, so a rewritten branch costs the same as an appended one.
//!
//! `refs/makepados/slot-a` and `slot-b` hold the commit each slot's kernel and resident were built
//! from. `refs/makepados/active` is a symbolic ref to one of them, so the running slot and its
//! commit change in one rename and cannot disagree. One updater writes these refs.
//!
//! An update goes: [`fetch_tracked`], then [`advance_active`]. When that answers
//! [`UpdateKind::SlotBRebuildRequired`] nothing has moved: build the other slot, [`stage_slot`],
//! mark it bootable, reboot, and report what came up with [`boot_slot`].
#![forbid(unsafe_code)]

use std::fs;

use crate::follow::{self, Fetched, History, Source};
use crate::update::{classify_update, UpdateBoundary, UpdateClassification, UpdateKind};
use crate::{config, refs, worktrees, GitError, GitHttpRequest, GitHttpResponse, HttpSyncHooks, ObjectId, RefTarget, Repository};

const REMOTE: &str = "origin";

/// The branch a node follows. Kept in the repository's config as an ordinary `origin` remote whose
/// only refspec is this branch, so stock git reads it too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackedRef {
    pub remote_url: String,
    pub branch: String,
    /// Allow `http://` to the local network. Whoever controls that network then chooses the code
    /// this node runs.
    pub allow_insecure_lan: bool,
}

impl TrackedRef {
    pub fn refspec(&self) -> String {
        format!("+refs/heads/{}:{}", self.branch, self.tracking_ref())
    }

    /// Where a fetch records the remote's tip.
    pub fn tracking_ref(&self) -> String {
        format!("refs/remotes/{REMOTE}/{}", self.branch)
    }

    /// The tracked branch in the repository's config; `None` when `origin` names no single branch.
    pub fn load(repo: &Repository) -> Result<Option<Self>, GitError> {
        let text = config::read_file(&repo.common_dir.join("config"))?;
        let get = |name: &str| config::get(&text, &format!("remote.{REMOTE}.{name}"));
        let (Some(remote_url), Some(refspec)) = (get("url")?, get("fetch")?) else { return Ok(None) };
        let source = refspec.split(':').next().unwrap_or_default();
        let Some(branch) = source.trim_start_matches('+').strip_prefix("refs/heads/").filter(|b| !b.contains('*')) else {
            return Ok(None);
        };
        let allow_insecure_lan = get("allowInsecureLan")?.as_deref().and_then(config::parse_bool).unwrap_or(false);
        let tracked = Self { remote_url, branch: branch.into(), allow_insecure_lan };
        tracked.check()?;
        Ok(Some(tracked))
    }

    pub fn save(&self, repo: &Repository) -> Result<(), GitError> {
        self.check()?;
        let path = repo.common_dir.join("config");
        let mut text = config::read_file(&path)?;
        let lan = self.allow_insecure_lan.to_string();
        for (name, value) in [("url", self.remote_url.as_str()), ("fetch", &self.refspec()), ("allowInsecureLan", &lan)] {
            text = config::set(&text, &format!("remote.{REMOTE}.{name}"), value)?;
        }
        config::write_file(&path, &text)
    }

    fn check(&self) -> Result<(), GitError> {
        worktrees::validate_branch_name(&self.branch)?;
        follow::fetch_source(&self.remote_url, self.allow_insecure_lan).map(|_| ())
    }
}

/// Fetch the tracked branch's tip commit and move its tracking ref there, also when the branch was
/// rewritten. No slot moves. A remote that still knows one of the pinned commits sends only what
/// changed since; any other sends the whole snapshot.
pub fn fetch_tracked(
    repo: &mut Repository,
    tracked: &TrackedRef,
    http: &mut dyn FnMut(&GitHttpRequest) -> Result<GitHttpResponse, String>,
    hooks: &mut dyn HttpSyncHooks,
) -> Result<Fetched, GitError> {
    tracked.check()?;
    let config = config::read_file(&repo.common_dir.join("config"))?;
    let url = follow::instead_of(&config, &tracked.remote_url);
    let source = Source {
        from: follow::fetch_source(&url, tracked.allow_insecure_lan)?,
        remote: REMOTE,
        branch: &tracked.branch,
        history: History::TipOnly,
    };
    let slots = Slots::read(repo)?;
    let held = [slots.active_commit(), slots.a, slots.b].into_iter().flatten().collect();
    follow::fetch_branch(repo, source, held, http, hooks)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    A,
    B,
}

pub const ACTIVE_REF: &str = "refs/makepados/active";

impl Slot {
    pub fn other(self) -> Slot {
        match self {
            Slot::A => Slot::B,
            Slot::B => Slot::A,
        }
    }

    pub fn ref_name(self) -> &'static str {
        match self {
            Slot::A => "refs/makepados/slot-a",
            Slot::B => "refs/makepados/slot-b",
        }
    }
}

/// The commit each slot is bound to, and the slot that runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Slots {
    pub a: Option<ObjectId>,
    pub b: Option<ObjectId>,
    pub active: Option<Slot>,
}

impl Slots {
    pub fn read(repo: &Repository) -> Result<Self, GitError> {
        let bound = |slot: Slot| follow::optional_ref(repo.resolve_ref(slot.ref_name()));
        let active = match refs::read_ref_in(&repo.git_dir, &repo.common_dir, ACTIVE_REF)? {
            None => None,
            Some(RefTarget::Symbolic(name)) if name == Slot::A.ref_name() => Some(Slot::A),
            Some(RefTarget::Symbolic(name)) if name == Slot::B.ref_name() => Some(Slot::B),
            Some(other) => return Err(GitError::InvalidRef(format!("{ACTIVE_REF} names no slot: {other:?}"))),
        };
        Ok(Self { a: bound(Slot::A)?, b: bound(Slot::B)?, active })
    }

    pub fn commit(&self, slot: Slot) -> Option<ObjectId> {
        match slot {
            Slot::A => self.a,
            Slot::B => self.b,
        }
    }

    pub fn active_commit(&self) -> Option<ObjectId> {
        self.active.and_then(|slot| self.commit(slot))
    }

    /// The slot the next build goes into: A on a node that never booted one.
    pub fn inactive(&self) -> Slot {
        self.active.map_or(Slot::A, Slot::other)
    }
}

/// Move the running slot to `commit` when its kernel and resident are the ones already running.
/// With [`UpdateKind::SlotBRebuildRequired`] no ref has moved.
pub fn advance_active(
    repo: &mut Repository,
    commit: &ObjectId,
    boundary: &UpdateBoundary,
) -> Result<UpdateClassification, GitError> {
    let slots = Slots::read(repo)?;
    let (Some(active), Some(from)) = (slots.active, slots.active_commit()) else {
        return Err(GitError::RefNotFound(ACTIVE_REF.into()));
    };
    let update = classify_update(repo, &from, commit, boundary)?;
    if update.kind != UpdateKind::SlotBRebuildRequired && from != *commit {
        refs::write_ref_durable(&repo.common_dir, active.ref_name(), commit)?;
    }
    Ok(update)
}

/// Bind the slot that is not running to the commit it was just built from, and name it. Call this
/// after the slot's image is written and before the boot loader may start it.
pub fn stage_slot(repo: &mut Repository, commit: &ObjectId) -> Result<Slot, GitError> {
    let tree = repo.read_commit(commit)?.tree;
    repo.read_tree(&tree)?;
    let slot = Slots::read(repo)?.inactive();
    refs::write_ref_durable(&repo.common_dir, slot.ref_name(), commit)?;
    Ok(slot)
}

/// Record the slot the machine came up in: the new one, or the old one after a failed boot. Call
/// this once at boot, before the updater starts; it clears the locks a power cut left on the refs
/// of this module, which would otherwise refuse every later update.
pub fn boot_slot(repo: &mut Repository, booted: Slot) -> Result<ObjectId, GitError> {
    for name in [ACTIVE_REF, Slot::A.ref_name(), Slot::B.ref_name()] {
        let lock = repo.common_dir.join(format!("{name}.lock"));
        match fs::remove_file(&lock) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(GitError::io_at("remove", &lock, e)),
            _ => {}
        }
    }
    let slots = Slots::read(repo)?;
    let commit = slots.commit(booted).ok_or_else(|| GitError::RefNotFound(booted.ref_name().into()))?;
    repo.read_commit(&commit)?;
    if slots.active != Some(booted) {
        refs::write_symbolic_ref_durable(&repo.common_dir, ACTIVE_REF, booted.ref_name())?;
    }
    Ok(commit)
}
