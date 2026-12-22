//! The resident's installed source is the only producer of the Store pages
//! used by leases. Build with the same private dispatch and crate recipe as
//! a lease, without starting a domain or running the application.

use crate::cache::{
    pool_publish::PoolPublisher,
    pool_runtime::{embedded_key, host_abi_flags, LiveBackend, LivePoolSession, LiveWrite, SourceClocks},
    Cache,
};
use crate::jit::{self, Unit};
use relax_pool_wire::SourceFence;
use std::sync::Arc;

type Pause<'a> = dyn Fn() -> Result<bool, &'static str> + Sync + 'a;

#[derive(Debug)]
pub enum PrepareError {
    /// Compiler demand or pressure can interrupt the pass even when the
    /// host's foreground pause probe never fires.
    Interrupted,
    Refused(String),
}

impl From<String> for PrepareError {
    fn from(why: String) -> Self { Self::Refused(why) }
}

impl From<&str> for PrepareError {
    fn from(why: &str) -> Self { Self::Refused(why.into()) }
}

fn check(source: SourceFence, overlay: u64, clocks: &SourceClocks, pause: &Pause<'_>) -> Result<(), String> {
    if source.seal.is_zero() || clocks() != (source.sequence, overlay) {
        return Err("prewarm source changed".into());
    }
    if pause()? { return Err("prewarm paused".into()); }
    Ok(())
}

/// Only the trusted loader can supply this freshly constructed, unpublished
/// unit. All codegen workers join before its owner can retire it. The result
/// contains unlinked records and the original source fence, never the unit.
pub(super) fn prepare<B: LiveBackend>(u: &mut Unit, root: u32, package: &str,
    publisher: Arc<PoolPublisher<B>>, source: SourceFence, overlay: u64, clocks: SourceClocks,
    workers: usize, pause: &Pause<'_>) -> Result<LiveWrite<B>, PrepareError> {
    if crate::vfs::source().is_some() || super::current_lease().is_some() || crate::owner::is_owner()
        || !u.aux || u.tier1.is_some() || u.immutable_dispatch() || u.cache.is_some() || u.prog.has_edit_versions() {
        return Err("expected a fresh installed prewarm unit".into());
    }
    check(source, overlay, &clocks, pause)?;
    let inputs = u.prog.crates.get(root as usize).and_then(|c| c.env()).and_then(|env| env.lease_inputs())
        .ok_or("missing prewarm input ledger")?.clone();
    let mut cache = Cache::open_pool_for_unit(u)?;
    cache.set_lease_inputs(inputs);
    let options = &u.session.options;
    let writer = LivePoolSession::for_lease_prewarm(&mut cache, publisher, embedded_key(package, options),
        host_abi_flags(options), clocks.clone(), source, overlay);
    u.set_cache(cache);
    // Keep verified bodies until the bounded O3 pass has inspected them.
    // The entire private front is released before publication.
    u.keep_compile_state = true;
    let roots = crate::owner::call(crate::owner::Class::Background, || {
        jit::BootSlots::resolve(u, root).map(|slots| slots.entries().collect::<Vec<_>>())
    })?;
    check(source, overlay, &clocks, pause)?;
    // SAFETY: this is an exclusive, pinned auxiliary unit. The walk joins
    // every worker and no program thread can enter these startup slots.
    let (walk, _) = unsafe { jit::try_precompile_o3_parallel(u, &roots, workers, pause, &|_| {}) }?;
    check(source, overlay, &clocks, pause)?;
    // SAFETY: the same private unit stays pinned while the off-owner upgrade
    // and record drain finish. No process-global tier worker can access it.
    let (upgrades, write) = unsafe {
        let jit::o3_baseline::LeaseUpgrade::Complete(upgrades) = jit::o3_baseline::upgrade_lease(u, || pause() != Ok(false)) else {
            return Err(PrepareError::Interrupted);
        };
        check(source, overlay, &clocks, pause)?;
        let write = jit::with_background_cache_records(u, |unit| unit.cache.as_mut().and_then(|c| writer.snapshot(c)));
        (upgrades, write)
    };
    check(source, overlay, &clocks, pause)?;
    write.filter(|w| w.o3_functions() != 0).ok_or_else(|| {
        let (recorded, refused) = u.cache.as_ref().map_or((0, 0), |c| (c.stats.recorded, c.stats.unencodable));
        PrepareError::Refused(format!("no publishable O3 prewarm bodies (walked {}, built {} O3 and {} fallback, upgraded {upgrades}, recorded {recorded}, unencodable {refused})",
            walk.visited, walk.compiled_o3, walk.compiled_fallback))
    })
}

/// The trusted binary remains the root for both profiles. The resolver
/// applies the profile to its dependencies and their build scripts without
/// switching to a test harness or executing tests.
pub(super) fn resolve_installed(session: &Arc<crate::Session>, workspace: &str, package: &str,
    manifest: &str, flags: &[String], test_profile: Option<&str>) -> Result<crate::run::Resolved, String> {
    let resolved = crate::run::resolve_package(session, workspace, package, flags, "",
        &crate::dirs::relax_dir().display().to_string(), &crate::std_dir(), crate::run::ResolveFor::Prewarm, false, test_profile)
        .map_err(|why| match why {
            crate::run::ResolveError::ProvidedChanged(change) => format!("provided crate mismatch: {change:?}"),
            crate::run::ResolveError::Failed(e) => e,
        })?;
    let g = &resolved.g;
    if std::path::Path::new(&g.pkg[g.root].0).join("Cargo.toml") != std::path::Path::new(manifest) {
        return Err("prewarm package does not match the catalog".into());
    }
    Ok(resolved)
}

/// Prepare the installed catalog binary on the existing prewarm worker.
/// The caller checks the boot seal and both clocks before selecting the
/// package, and admits the returned write under its usual publication gate.
#[cfg(feature = "makepados")]
pub fn installed(parent: &crate::Session, package: &str, manifest: &str, flags: &[String],
    test_profile: Option<&str>, source: SourceFence, overlay: u64, clocks: SourceClocks, workers: usize, pause: &Pause<'_>)
    -> Result<Option<LiveWrite<crate::store::pool_pal::PoolStore>>, PrepareError> {
    if crate::vfs::source().is_some() || super::current_lease().is_some() || crate::owner::is_owner() {
        return Err("installed prewarm requires the resident worker".into());
    }
    if !jit::o3_baseline::enabled() || !parent.options.tier1 { return Ok(None); }
    check(source, overlay, &clocks, pause)?;
    let (session, workspace) = super::lease_session(parent);
    if workspace != "/src" || crate::vfs::relative_path(manifest, &workspace).is_none() {
        return Err("prewarm requires the installed workspace".into());
    }
    let (mut owned, loaded) = {
        let _job = jit::compile_job();
        let _graph = super::lease_graph();
        check(source, overlay, &clocks, pause)?;
        let resolved = resolve_installed(&session, &workspace, package, manifest, flags, test_profile)?;
        check(source, overlay, &clocks, pause)?;
        super::lease_front(&session, &workspace, &resolved.g, &resolved.order, &resolved.cfgs, super::LoadFor::Prewarm)?
    };
    prepare(&mut owned.unit, loaded.root_crate, package, crate::store::makepados_pool().clone(),
        source, overlay, clocks, workers, pause).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prewarm_refuses_missing_proof_moved_clocks_and_pressure() {
        let fence = SourceFence { sequence: 3, seal: relax_pool_wire::Digest32([1; 32]) };
        let clocks: SourceClocks = Arc::new(|| (3, 5));
        let ready = || Ok(false);
        assert_eq!(check(fence, 5, &clocks, &ready), Ok(()));
        assert!(check(SourceFence { sequence: 3, ..Default::default() }, 5, &clocks, &ready).is_err());
        assert!(check(SourceFence { sequence: 4, ..fence }, 5, &clocks, &ready).is_err());
        assert!(check(fence, 6, &clocks, &ready).is_err());
        assert!(check(fence, 5, &clocks, &|| Ok(true)).is_err());
        assert_eq!(check(fence, 5, &clocks, &|| Err("cancelled")), Err("cancelled".into()));
    }
}
