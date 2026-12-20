//! The gate in front of a PoolV2-direct launch on MakepadOS. The resident (`makepad-jit`) and the
//! image tools ask the same questions before code from a v2 generation may run: does this
//! receiver speak the sealed PAL, does the stored app seal name this receiver's build, and does
//! the boot manifest the image carries name the same build as its seal. Any refusal sends the
//! launch to the legacy or cold path; mismatched code never runs.

use super::{domain_digest, pool_app_digest, seal_mismatch, JitBootManifest, PackIdentity, PoolApp, PoolSealInputs, PoolTarget, SealError,
    SealField};
use crate::pool_wire::index::Index;
use crate::pool_wire::recipe::{AppRecipe, AppSeal};
use crate::pool_wire::record::ABI_A64_LSE;
use crate::pool_wire::WireError;
use core::fmt;

/// The first PAL that seals launches: v22 adds `vm_mincore`, so a PoolV2 run's memory barrier
/// reports residency instead of guessing it.
pub const POOL_BOOT_MIN_PAL: u32 = 22;

/// The launch profile a MakepadOS app is sealed for.
pub const POOL_PROFILE: &str = "release";

/// The CPU capability bits a body may use on a receiver: its partition's atomics class. The
/// resident image runs on every CPU of its partition (x86-64 baseline, ARMv8.0, ARMv8.1 LSE).
pub const fn receiver_cpu_features(target: PoolTarget) -> u32 {
    match target {
        PoolTarget::Aarch64LinuxLse | PoolTarget::Aarch64MacosLse => ABI_A64_LSE,
        PoolTarget::Aarch64LinuxLlsc | PoolTarget::X86_64Linux | PoolTarget::X86_64Macos => 0,
    }
}

/// The seal inputs of `app` on a MakepadOS receiver. Every identity the v1 manifest also binds
/// (codegen and front epochs, host and PAL ABI, overlay digest, options) comes from `manifest`,
/// so the two never disagree. `std_digest` is the compiler's std source digest and `binary` the
/// Merkle SHA-256 of the unpacked resident ELF (see `crate::lz4_boot::elf_merkle_sha256`).
/// The image producer and the resident both seal through this.
pub fn receiver_seal_inputs<'a>(manifest: &JitBootManifest, app: PoolApp, target: PoolTarget,
    (base, commercial): (PackIdentity, Option<PackIdentity>), cfgs: &'a [&'a str], std_digest: &'a str, binary: [u8; 32]) -> PoolSealInputs<'a> {
    PoolSealInputs {
        app: app.id(), target, profile: POOL_PROFILE, cpu_features: receiver_cpu_features(target), base, commercial, std_digest, cfgs, binary,
        codegen_id: manifest.relax_codegen_id, front_id: manifest.relax_front_id, codegen_opts_hash: manifest.codegen_opts_hash,
        host_abi: manifest.provided_host_abi_sha256, overlay_diff_sha256: manifest.overlay_diff_sha256,
    }
}

impl PoolSealInputs<'_> {
    /// Validate the three fields measurable from install media for every
    /// application. The resident checks the compiler and PAL at launch.
    pub fn check_pristine_index(&self, index: &Index<'_>) -> Result<(), WireError> {
        use crate::pool_wire::{index::{AppEntry, Section}, WireReader};
        let apps = index.bytes(Section::Apps);
        if apps.is_empty() { return Ok(()); } // A physical function batch.
        let source = super::pristine_pool_source_seal(self).map_err(|_| WireError::Invalid { field: "source seal" })?;
        let binary = domain_digest(b"MKPBIN02", &[&self.binary]);
        let std = domain_digest(b"MKPSTD02", &[self.std_digest.as_bytes()]);
        for row in apps.chunks_exact(AppEntry::LEN) {
            let app = AppEntry::decode(&mut WireReader::new(row))?;
            let seal = index.recipe(&app)?.seal;
            if seal.source_seal != source.digest || seal.build_env_digest != binary || seal.std_digest != std {
                return Err(WireError::Invalid { field: "pool has different JIT, std or source packs, or local edits" });
            }
        }
        Ok(())
    }
}

impl PoolApp {
    /// The child uses the running WM's measured receiver, sources and release
    /// profile. The caller must fence both source and overlay generations before
    /// reusing that measurement and again before committing the child.
    pub fn child_seal(self, target: PoolTarget, wm: &AppSeal) -> Result<AppSeal, SealError> {
        if !matches!(self, PoolApp::Child(_)) || !super::warm_apps(target).contains(&self)
            || wm.key.target_triple_digest != target.digest() || wm.key.app_id_digest != pool_app_digest(PoolApp::Wm.id())
            || wm.key.profile_digest != domain_digest(b"MKPPRF02", &[POOL_PROFILE.as_bytes()]) {
            return Err(SealError::UnsupportedPairing);
        }
        if wm.feature_flags != u64::from(receiver_cpu_features(target)) { return Err(SealError::CpuFeatures); }
        let mut child = *wm;
        child.key.app_id_digest = pool_app_digest(self.id());
        Ok(child)
    }
}

/// Why a launch does not run from the v2 generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PoolBootRefusal {
    /// The run selected the legacy backend.
    Disabled,
    /// The kernel's PAL, the PAL this resident was built against and the compiler's sealed PAL
    /// disagree, or predate [`POOL_BOOT_MIN_PAL`].
    PalVersion { kernel: u32, host: u32, compiler: u32 },
    /// The receiver could not build its own seal.
    Seal(SealError),
    /// The source tree has no generation fence to seal (an old PAL or an unreadable overlay).
    SourceUnsealed,
    /// No generation is published.
    NoGeneration,
    /// The generation holds no record of the app.
    NoApp,
    /// The stored seal names another build; the first field that differs.
    SealMismatch(SealField),
    /// The seal and the boot manifest name different builds; the first field that differs.
    Manifest(SealField),
    /// The generation did not read or decode.
    Wire(WireError),
}

impl PoolBootRefusal {
    /// A short stable name for logs and the flight recorder.
    pub const fn label(self) -> &'static str {
        match self {
            PoolBootRefusal::Disabled => "disabled",
            PoolBootRefusal::PalVersion { .. } => "pal_version",
            PoolBootRefusal::Seal(_) => "seal",
            PoolBootRefusal::SourceUnsealed => "source_unsealed",
            PoolBootRefusal::NoGeneration => "no_generation",
            PoolBootRefusal::NoApp => "no_app",
            PoolBootRefusal::SealMismatch(_) => "seal_mismatch",
            PoolBootRefusal::Manifest(_) => "manifest_mismatch",
            PoolBootRefusal::Wire(_) => "wire",
        }
    }
}

impl From<SealError> for PoolBootRefusal {
    fn from(e: SealError) -> Self {
        PoolBootRefusal::Seal(e)
    }
}

impl fmt::Display for PoolBootRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PoolBootRefusal::Disabled => f.write_str("the run selected the legacy backend"),
            PoolBootRefusal::PalVersion { kernel, host, compiler } => {
                write!(f, "PAL v{kernel} (resident v{host}, compiler v{compiler}); sealed launches need matching v{POOL_BOOT_MIN_PAL}+")
            }
            PoolBootRefusal::Seal(e) => write!(f, "no receiver seal: {e}"),
            PoolBootRefusal::SourceUnsealed => f.write_str("no source generation fence"),
            PoolBootRefusal::NoGeneration => f.write_str("no published generation"),
            PoolBootRefusal::NoApp => f.write_str("the generation holds no record of the app"),
            PoolBootRefusal::SealMismatch(field) => write!(f, "stored seal differs in {field:?}"),
            PoolBootRefusal::Manifest(field) => write!(f, "seal and boot manifest differ in {field:?}"),
            PoolBootRefusal::Wire(e) => write!(f, "generation unreadable: {e:?}"),
        }
    }
}

/// Checks that the running kernel, this resident and the compiler agree on one PAL that seals
/// launches. A seal binds the PAL only through its host ABI digest, so a receiver that runs on
/// another PAL than it was built for must refuse before it builds an expected seal at all.
pub fn check_receiver_pal(kernel: u32, host: u32, compiler: u32) -> Result<(), PoolBootRefusal> {
    if kernel != host || host != compiler || kernel < POOL_BOOT_MIN_PAL {
        return Err(PoolBootRefusal::PalVersion { kernel, host, compiler });
    }
    Ok(())
}

/// Checks that `seal` names the build `manifest` names, for `app` on `target`: the partition,
/// the app, codegen with front epoch, the host and PAL ABI, and the selected options. An image
/// carries both, and they must never disagree.
pub fn check_seal_against_manifest(seal: &AppSeal, manifest: &JitBootManifest, app: &str, target: PoolTarget) -> Result<(), PoolBootRefusal> {
    let checks = [
        (SealField::Target, seal.key.target_triple_digest == target.digest()),
        (SealField::Codegen, seal.codegen_id == domain_digest(b"MKPCGN02", &[&manifest.relax_codegen_id, &manifest.relax_front_id])),
        (SealField::HostAbi, seal.host_provided_abi.0 == manifest.provided_host_abi_sha256),
        (SealField::Options, seal.profile_flags == manifest.codegen_opts_hash),
        (SealField::App, seal.key.app_id_digest == pool_app_digest(app)),
    ];
    match checks.into_iter().find(|(_, same)| !same) {
        Some((field, _)) => Err(PoolBootRefusal::Manifest(field)),
        None => Ok(()),
    }
}

/// The recipe of the app `expected` names, when its stored seal is exactly `expected`.
pub fn select_pool_app<'a>(index: &Index<'a>, expected: &AppSeal) -> Result<AppRecipe<'a>, PoolBootRefusal> {
    let app = match index.app(expected.key) {
        Ok(app) => app,
        // The app table's lookup reports an absent key this way; every other error is damage.
        Err(WireError::Invalid { field: "missing index key" }) => return Err(PoolBootRefusal::NoApp),
        Err(e) => return Err(PoolBootRefusal::Wire(e)),
    };
    let recipe = index.recipe(&app).map_err(PoolBootRefusal::Wire)?;
    match seal_mismatch(expected, &recipe.seal) {
        Some(field) => Err(PoolBootRefusal::SealMismatch(field)),
        None => Ok(recipe),
    }
}

// The WM headset worker calls libasound only after finding a matching USB sound card under
// /sys/class/sound. MakepadOS has no Linux sound cards, so these calls stay dormant.
const WM_OPTIONAL_MIXER: &[&str] = &[
    "snd_mixer_open", "snd_mixer_attach", "snd_mixer_selem_register", "snd_mixer_load",
    "snd_mixer_close", "snd_mixer_first_elem", "snd_mixer_elem_next", "snd_mixer_selem_get_name",
    "snd_mixer_selem_get_index", "snd_mixer_selem_has_capture_volume", "snd_mixer_selem_get_capture_dB_range",
    "snd_mixer_selem_get_capture_dB", "snd_mixer_selem_set_capture_dB_all", "snd_strerror",
];

/// Foreign functions `app` may name without the receiver providing them. The producer records
/// with this list and the receiver links with it, so both sides agree on what may stay absent.
pub const fn optional_imports(app: PoolApp) -> &'static [&'static str] {
    match app {
        PoolApp::Wm => WM_OPTIONAL_MIXER,
        PoolApp::Dso | PoolApp::Sandbox | PoolApp::Child(_) => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::super::pool_fixture::{inputs, pool, seal, AppSpec};
    use super::super::{pool_app_seal, pristine_pool_source_seal, JIT_MANIFEST_MAGIC, JIT_MANIFEST_VERSION};
    use super::*;
    use crate::pool_wire::NeverCancel;

    fn manifest_of(i: &PoolSealInputs<'_>) -> JitBootManifest {
        JitBootManifest {
            magic: JIT_MANIFEST_MAGIC, version: JIT_MANIFEST_VERSION, flags: 0, app_id_hash: 0, target_tag_hash: 0,
            relax_codegen_id: i.codegen_id, relax_front_id: i.front_id, git_head_oid: i.base.head, git_root_tree_oid: i.base.root,
            overlay_diff_sha256: i.overlay_diff_sha256, provided_host_abi_sha256: i.host_abi, codegen_opts_hash: i.codegen_opts_hash,
            startup_slot_count: 0, last_cold_compile_ms: 0, last_warm_load_ms: 0, crc32: 0,
        }
    }

    /// Runs `check` on the decoded current generation of `apps`.
    fn with_index<T>(apps: &[AppSpec], check: impl FnOnce(&Index<'_>) -> T) -> T {
        let generation = pool(7, apps, &[1, 2], 2);
        check(&Index::decode(&generation.root, generation.tuple, &NeverCancel).unwrap())
    }

    #[test]
    fn receiver_pal_must_match_and_seal() {
        assert_eq!(check_receiver_pal(22, 22, 22), Ok(()));
        for (kernel, host, compiler) in [(21, 22, 22), (22, 21, 22), (22, 22, 23), (21, 21, 21)] {
            assert_eq!(check_receiver_pal(kernel, host, compiler), Err(PoolBootRefusal::PalVersion { kernel, host, compiler }));
        }
    }

    #[test]
    fn a_matching_seal_selects_its_recipe() {
        let wm = seal(&inputs("wm", PoolTarget::X86_64Linux));
        let recipe = with_index(&[AppSpec::new(wm, &[1, 2, 3], &[1])], |index| select_pool_app(index, &wm).map(|r| r.seal));
        assert_eq!(recipe, Ok(wm));
    }

    #[test]
    fn a_pal_or_host_abi_change_refuses_the_stored_app() {
        let stored = seal(&inputs("wm", PoolTarget::X86_64Linux));
        // A PAL bump changes the host ABI digest the receiver measures.
        let receiver = seal(&PoolSealInputs { host_abi: [11; 32], ..inputs("wm", PoolTarget::X86_64Linux) });
        let got = with_index(&[AppSpec::new(stored, &[1, 2], &[])], |index| select_pool_app(index, &receiver).map(|r| r.seal));
        assert_eq!(got, Err(PoolBootRefusal::SealMismatch(SealField::HostAbi)));
        let rebuilt = seal(&PoolSealInputs { binary: [12; 32], ..inputs("wm", PoolTarget::X86_64Linux) });
        let got = with_index(&[AppSpec::new(stored, &[1, 2], &[])], |index| select_pool_app(index, &rebuilt).map(|r| r.seal));
        assert_eq!(got, Err(PoolBootRefusal::SealMismatch(SealField::Binary)));
    }

    #[test]
    fn an_absent_app_is_no_app_not_damage() {
        let dso = seal(&inputs("dso", PoolTarget::Aarch64LinuxLlsc));
        let wm = seal(&inputs("wm", PoolTarget::Aarch64LinuxLlsc));
        let got = with_index(&[AppSpec::new(dso, &[1, 2], &[])], |index| select_pool_app(index, &wm).map(|r| r.seal));
        assert_eq!(got, Err(PoolBootRefusal::NoApp));
    }

    #[test]
    fn the_seal_must_name_the_manifest_build() {
        let i = inputs("wm", PoolTarget::Aarch64LinuxLse);
        let s = seal(&i);
        let m = manifest_of(&i);
        assert_eq!(check_seal_against_manifest(&s, &m, "wm", PoolTarget::Aarch64LinuxLse), Ok(()));
        assert_eq!(check_seal_against_manifest(&s, &m, "wm", PoolTarget::X86_64Linux), Err(PoolBootRefusal::Manifest(SealField::Target)));
        assert_eq!(check_seal_against_manifest(&s, &m, "dso", PoolTarget::Aarch64LinuxLse), Err(PoolBootRefusal::Manifest(SealField::App)));
        let cases = [
            (JitBootManifest { relax_front_id: [0x99; 16], ..m }, SealField::Codegen),
            (JitBootManifest { provided_host_abi_sha256: [0x99; 32], ..m }, SealField::HostAbi),
            (JitBootManifest { codegen_opts_hash: 0x99, ..m }, SealField::Options),
        ];
        for (changed, field) in cases {
            assert_eq!(check_seal_against_manifest(&s, &changed, "wm", PoolTarget::Aarch64LinuxLse), Err(PoolBootRefusal::Manifest(field)));
        }
    }

    #[test]
    fn receiver_inputs_seal_what_the_manifest_names() {
        let i = inputs("wm", PoolTarget::Aarch64LinuxLse);
        let m = manifest_of(&i);
        let r = receiver_seal_inputs(&m, PoolApp::Wm, PoolTarget::Aarch64LinuxLse, (i.base, i.commercial), i.cfgs, i.std_digest, i.binary);
        let s = pool_app_seal(&r, &pristine_pool_source_seal(&r).unwrap()).unwrap();
        assert_eq!(s, seal(&i));
        assert_eq!(check_seal_against_manifest(&s, &m, "wm", PoolTarget::Aarch64LinuxLse), Ok(()));
        assert_eq!(receiver_cpu_features(PoolTarget::Aarch64LinuxLlsc), 0);
    }

    #[test]
    fn children_use_their_own_keys_and_the_wm_receiver() {
        use super::super::{check_warm_pairing, warm_apps, warm_pairing_digest};
        use PoolTarget::*;
        for target in [X86_64Linux, Aarch64LinuxLse, Aarch64LinuxLlsc] {
            let wm = seal(&inputs("wm", target));
            for &app in warm_apps(target) {
                if matches!(app, PoolApp::Dso | PoolApp::Wm) { continue; }
                let spec = app.child_spec().unwrap();
                assert_eq!(PoolApp::child(spec.app_id), Some(app));
                assert_eq!(PoolApp::child(spec.package_name), Some(app));
                assert_eq!(check_warm_pairing(target, app.id()), Ok(()));
                let child = app.child_seal(target, &wm).unwrap();
                assert_ne!(child.key, wm.key);
                assert_eq!(child, seal(&inputs(spec.app_id, target)));
                assert!(warm_pairing_digest(target, &child.key));
                assert!(check_warm_pairing(Aarch64MacosLse, app.id()).is_err());
                assert!(optional_imports(app).is_empty());
            }
        }
        for name in ["wm", "makepad-app-wm", "dso", "sandbox", "not-an-app"] {
            assert!(PoolApp::child(name).is_none());
        }
        for id in ["terminal", "msh", "mail", "calculator"] {
            let child = PoolApp::child(id).unwrap();
            assert_eq!(child.id(), id);
            assert!(child.child_seal(X86_64Linux, &seal(&inputs("wm", Aarch64LinuxLse))).is_err());
            assert!(child.child_seal(Aarch64LinuxLlsc, &seal(&inputs("dso", Aarch64LinuxLlsc))).is_err());
        }
        assert_eq!(PoolApp::child("calc"), PoolApp::child("calculator"));
    }

    #[test]
    fn only_the_wm_may_leave_its_mixer_unresolved() {
        assert!(optional_imports(PoolApp::Wm).contains(&"snd_mixer_open"));
        assert!(optional_imports(PoolApp::Dso).is_empty());
        assert!(optional_imports(PoolApp::Sandbox).is_empty());
    }
}
