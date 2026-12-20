//! The resident's key and anchor scope, and its provider source check.
use makepad_os_core::jit_manifest::{JitBootManifest, JIT_CACHE_DIR};
use relax_compiler::{
    codegen_id::{self, TargetKeyOverride}, dirs::{self, Anchors},
    jit::cache_target::MakepadOsTarget, provided::{self, TargetProvidedSpec},
    srchash::SrcPkg, Session,
};
use std::path::PathBuf;

// The commercial pack is mounted at /src/apps/commercial by the resident.
const ROOTS: &[&str] = &["/src", "/std"];

pub struct TargetScope(Option<Anchors>, Option<TargetKeyOverride>);

impl TargetScope {
    pub fn enter(session: &Session, target: MakepadOsTarget, manifest: &JitBootManifest) -> Result<Self, String> {
        let keys = TargetKeyOverride::for_prewarm(session, target,
            u128::from_le_bytes(manifest.relax_codegen_id), u128::from_le_bytes(manifest.relax_front_id))?;
        let anchors = Anchors::of(&[("run", JIT_CACHE_DIR), ("cargo", "/tmp/.cargo"), ("ws", "/src"), ("std", "/std")], "/std");
        Ok(Self(dirs::set_target_anchors_override(Some(anchors)), codegen_id::set_target_key_override(Some(keys))))
    }
}

impl Drop for TargetScope {
    fn drop(&mut self) {
        codegen_id::set_target_key_override(self.1);
        dirs::set_target_anchors_override(self.0.take());
    }
}

/// Checks the packed providers' sources against the JIT ELF's. A changed HAL is fatal; any
/// other provider compiles from the packed sources, on the receiver too.
pub fn check_providers(providers: &[TargetProvidedSpec], pkgs: &[SrcPkg]) -> Result<(), String> {
    // The ELF preserves registration order. binding_identities() sorts by name.
    let names: Vec<_> = providers.iter().map(|p| p.name.as_str()).collect();
    let roots: Vec<_> = ROOTS.iter().map(PathBuf::from).collect();
    for (name, result, _) in provided::check_sources_each_in_tree_per_crate(pkgs, &names, &roots) {
        if let Err(why) = result {
            if name == "makepad_hal" { return Err(format!("JIT ELF and packed HAL differ: {why:?}")); }
            eprintln!("jit-prewarm: using packed sources for {name}: {why:?}");
        }
    }
    Ok(())
}
