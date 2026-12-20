//! Installer transport for self-contained, unlinked Relax cache rows. The
//! enclosing image authenticates this table, just like a native code snapshot.
//! Each receiving front must also verify the lowering before re-keying a row.
//! For the v2 pool it also holds the board/app matrix ([`warm_apps`]) and an app's O3 coverage.
use super::{hash_app_id, hash_target_tag, overlay_hasher, pool_app_digest, JitBootManifest, PoolTarget, SealError, Sha256};
use crate::jit_prewarm::{find_prewarm_app, PrewarmAppSpec, SHIPPED_PREWARM_APPS};
use crate::lz4_boot;
use crate::pool_wire::index::Index;
use crate::pool_wire::recipe::{AppKey, AppSeal};
use crate::pool_wire::{to_usize, Cancel, TierRank, WireError};
use alloc::{borrow::Cow, string::String, vec::Vec};

/// Kept separate from the native cache directory which a cold boot clears.
pub const JIT_BASELINE_SEED_PATH: &str = "/cache/jit_baseline.seed";
const MAGIC: &[u8; 8] = b"MKPO3B01";
const MAX_DECODED_SEED_BYTES: u64 = 512 << 20;

fn seal(app: u64, target: u64, git: ([u8; 20], [u8; 20]), compiler: &str, rows: &[u8]) -> [u8; 32] {
    let mut sha = Sha256::new();
    sha.update(MAGIC);
    sha.update(&app.to_le_bytes());
    sha.update(&target.to_le_bytes());
    sha.update(&git.0);
    sha.update(&git.1);
    sha.update(&(compiler.len() as u64).to_le_bytes());
    sha.update(compiler.as_bytes());
    sha.update(rows);
    sha.finalize()
}

pub fn baseline_seed(app_id: &str, target_tag: &str, git: ([u8; 20], [u8; 20]), compiler: &str,
    rows: &[Vec<u8>]) -> Result<Vec<u8>, String> {
    if rows.is_empty() || git.0 == [0; 20] || git.1 == [0; 20] {
        return Err("baseline seed requires packed sources and at least one row".into());
    }
    let mut data = Vec::from(*MAGIC);
    data.extend_from_slice(&[0; 32]);
    for row in rows {
        if row.is_empty() { return Err("empty baseline row".into()); }
        let len = u32::try_from(row.len()).map_err(|_| "baseline row exceeds the record format")?;
        data.extend_from_slice(&len.to_le_bytes());
        data.extend_from_slice(row);
    }
    let hash = seal(hash_app_id(app_id), hash_target_tag(target_tag), git, compiler, &data[40..]);
    data[8..40].copy_from_slice(&hash);
    Ok(data)
}

/// Keep raw seeds mapped. Verify the optional container before checking the
/// inner table's source, compiler and target seal with `baseline_rows`.
pub fn decode_baseline_seed_bytes(data: &[u8]) -> Result<Cow<'_, [u8]>, &'static str> {
    if data.starts_with(MAGIC) { return Ok(Cow::Borrowed(data)); }
    let header = lz4_boot::parse_header(data, MAX_DECODED_SEED_BYTES).map_err(|e| match e {
        lz4_boot::Lz4BootError::OutputTooLarge => "oversized baseline seed",
        _ => "invalid baseline container",
    })?;
    let len = header.uncompressed_len as usize;
    let mut decoded = Vec::new();
    decoded.try_reserve_exact(len).map_err(|_| "no memory for baseline seed")?;
    decoded.resize(len, 0);
    lz4_boot::decompress_image(data, &mut decoded, MAX_DECODED_SEED_BYTES)
        .map_err(|_| "corrupt baseline container")?;
    if !decoded.starts_with(MAGIC) { return Err("invalid baseline header"); }
    Ok(Cow::Owned(decoded))
}

fn pop<'a>(rows: &mut &'a [u8]) -> Option<&'a [u8]> {
    let len = u32::from_le_bytes(rows.get(..4)?.try_into().ok()?) as usize;
    if len == 0 { return None; }
    let end = 4usize.checked_add(len)?;
    let bytes = rows.get(4..end)?;
    *rows = &rows[end..];
    Some(bytes)
}

/// Validate before yielding even one row. The slices borrow the original
/// mapping, so the receiver does not allocate another copy of the table.
pub fn baseline_rows<'a>(data: &'a [u8], m: &JitBootManifest, compiler: &str)
    -> Result<impl Iterator<Item = &'a [u8]> + 'a, &'static str> {
    if data.len() <= 40 || !data.starts_with(MAGIC) { return Err("invalid baseline header"); }
    if m.overlay_diff_sha256 != overlay_hasher().finalize() { return Err("source overlay present"); }
    let git = (m.git_head_oid, m.git_root_tree_oid);
    let mut rows = &data[40..];
    if git.0 == [0; 20] || git.1 == [0; 20] || data[8..40] != seal(m.app_id_hash, m.target_tag_hash, git, compiler, rows) {
        return Err("baseline seal mismatch");
    }
    let mut check = rows;
    while !check.is_empty() { pop(&mut check).ok_or("invalid baseline row")?; }
    Ok(core::iter::from_fn(move || pop(&mut rows)))
}

// ------------------------------------------------------------ v2 pool: board/app matrix, O3 coverage

// Mail is launchable from the WM but absent from the background O3 catalog.
const MAIL: PrewarmAppSpec = PrewarmAppSpec {
    app_id: "mail", package_name: "makepad-app-mail", manifest_path: "/src/apps/apps/mail/Cargo.toml",
    aliases: &[], cargo_features: &["standalone"], is_primary_wm: false,
};

/// A MakepadOS boot target or a WM child domain.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PoolApp {
    /// `makepad-dso`, from the commercial pack.
    Dso,
    /// `makepad-app-wm`, from the base pack.
    Wm,
    /// The x86-64 CPU-GOP Sandbox override.
    Sandbox,
    /// Canonical catalog id. Package names and aliases resolve before sealing.
    Child(&'static str),
}

impl PoolApp {
    /// The catalog plus Sandbox and Mail. Keep the two restricted targets first
    /// so all WM receivers can share the same slice of child apps.
    pub const ALL: [PoolApp; SHIPPED_PREWARM_APPS.len() + 2] = {
        let mut apps = [Self::Sandbox; SHIPPED_PREWARM_APPS.len() + 2];
        apps[1] = Self::Dso;
        apps[2] = Self::Wm;
        apps[3] = Self::Child(MAIL.app_id);
        let (mut i, mut next) = (0, 4);
        while i < SHIPPED_PREWARM_APPS.len() {
            let app = &SHIPPED_PREWARM_APPS[i];
            if !app.is_primary_wm && !matches!(app.app_id.as_bytes(), b"makepad-dso") {
                apps[next] = Self::Child(app.app_id);
                next += 1;
            }
            i += 1;
        }
        assert!(next == apps.len());
        apps
    };

    pub const fn id(self) -> &'static str {
        match self {
            PoolApp::Dso => "dso",
            PoolApp::Wm => "wm",
            PoolApp::Sandbox => "sandbox",
            PoolApp::Child(id) => id,
        }
    }

    pub fn parse(id: &str) -> Option<PoolApp> {
        PoolApp::ALL.into_iter().find(|a| a.id() == id)
    }

    /// Resolve foreground launch names without accepting a boot target as a child.
    pub fn child(name: &str) -> Option<PoolApp> {
        let name = name.trim();
        if name == MAIL.app_id || name == MAIL.package_name { return Some(Self::Child(MAIL.app_id)); }
        let spec = find_prewarm_app(if name == "calc" { "calculator" } else { name })?;
        Self::parse(spec.app_id).filter(|app| matches!(app, Self::Child(_)))
    }

    pub fn child_spec(self) -> Option<&'static PrewarmAppSpec> {
        let Self::Child(id) = self else { return None };
        if id == MAIL.app_id { return Some(&MAIL); }
        find_prewarm_app(id).filter(|app| app.app_id == id && Self::parse(id) == Some(self))
    }

    /// Built from the commercial pack.
    pub const fn needs_commercial(self) -> bool {
        matches!(self, PoolApp::Dso)
    }
}

/// A WM receiver can also link its child apps. Only the LL/SC target boots the
/// scope, which has different host exports. Sandbox always boots from source.
pub const fn warm_apps(target: PoolTarget) -> &'static [PoolApp] {
    match target {
        PoolTarget::Aarch64LinuxLlsc => PoolApp::ALL.split_at(1).1,
        PoolTarget::Aarch64LinuxLse | PoolTarget::X86_64Linux => PoolApp::ALL.split_at(2).1,
        PoolTarget::Aarch64MacosLse | PoolTarget::X86_64Macos => &[],
    }
}

/// Refuses an unsupported warm pairing before anything is built, packaged or imported. A
/// MakepadOS target takes only the apps its host boots warm ([`warm_apps`]). A desktop partition
/// takes any desktop package, never a MakepadOS board app.
pub fn check_warm_pairing(target: PoolTarget, app: &str) -> Result<(), SealError> {
    match PoolApp::parse(app) {
        Some(a) if warm_apps(target).contains(&a) => Ok(()),
        None if !target.makepados() && !app.is_empty() => Ok(()),
        _ => Err(SealError::UnsupportedPairing),
    }
}

/// Whether a sealed app key is a warm pairing a `target` receiver boots. Receivers see apps
/// only as digests.
pub fn warm_pairing_digest(target: PoolTarget, key: &AppKey) -> bool {
    let app_ok = if target.makepados() {
        warm_apps(target).iter().any(|a| pool_app_digest(a.id()) == key.app_id_digest)
    } else {
        PoolApp::ALL.iter().all(|a| pool_app_digest(a.id()) != key.app_id_digest)
    };
    key.target_triple_digest == target.digest() && app_ok
}

/// Baseline O3 coverage of one app's bindings in a generation, derived from its valid
/// selected winners.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct O3Coverage {
    pub slots: u64,
    /// Slots with a selected body.
    pub selected: u64,
    /// Selected bodies at verified baseline O3 or profiled O3.
    pub o3: u64,
    /// Compile-only slots among the required roots (entry, main, lang item, startup, ctors).
    pub compile_only_required: u64,
    /// Compile-only cold slots: a soft miss, compiled if ever reached.
    pub compile_only_cold: u64,
}

impl O3Coverage {
    /// Every selected body at O3 and every required root selected.
    pub fn complete(&self) -> bool {
        self.slots > 0 && self.o3 == self.selected && self.compile_only_required == 0
    }
}

/// The O3 coverage of the app `seal` names in a decoded generation.
pub fn pool_o3_coverage(index: &Index<'_>, seal: &AppSeal, cancel: &dyn Cancel) -> Result<O3Coverage, WireError> {
    let app = index.app(seal.key)?;
    let recipe = index.recipe(&app)?;
    if recipe.seal != *seal {
        return Err(WireError::Invalid { field: "app seal" });
    }
    let roots = [Some(recipe.entry), Some(recipe.main), recipe.lang_item].into_iter().flatten();
    O3Coverage::measure(app.binding_count, roots.chain(recipe.startup.iter()).chain(recipe.ctors.iter()), cancel, |slot| {
        let b = index.binding(&app, slot)?;
        b.selected.map(|s| index.lookup_function(b.fn_code_key, s.cert_digest).map(|f| f.verdict)).transpose()
    })
}

impl O3Coverage {
    /// Apply the same coverage rule to a decoded page or the writer's
    /// already checked election under a matching generation lease.
    pub fn measure(count: u64, roots: impl Iterator<Item = u64>, cancel: &dyn Cancel,
        mut selected: impl FnMut(u64) -> Result<Option<crate::pool_wire::TierVerdict>, WireError>) -> Result<Self, WireError> {
        let slots = to_usize(count, "app slots")?;
        let mut required = Vec::new();
        required.try_reserve_exact(slots).map_err(|_| WireError::NoRoom { at: 0, need: slots })?;
        required.resize(slots, false);
        for slot in roots {
            *required.get_mut(to_usize(slot, "slot ordinal")?).ok_or(WireError::OutOfBounds { field: "slot ordinal" })? = true;
        }
        let mut c = Self { slots: count, ..Self::default() };
        for (slot, &root) in required.iter().enumerate() {
            if slot % 1024 == 0 {
                cancel.progress();
                if cancel.cancelled() { return Err(WireError::Invalid { field: "cancelled" }); }
            }
            match selected(slot as u64)? {
                None if root => c.compile_only_required += 1,
                None => c.compile_only_cold += 1,
                Some(v) => {
                    c.selected += 1;
                    if v.verified && !v.provisional && v.rank >= TierRank::O3Baseline {
                        c.o3 += 1;
                    }
                }
            }
        }
        Ok(c)
    }
}
