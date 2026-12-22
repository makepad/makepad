//! The WM the host starts beside the Rigol's scope links from the scope's code pool generation:
//! the seal it derives from the scope's (`src/app_boot/desktop_beside.rs`) is the one
//! `jit-prewarm --app dso-wm` publishes the WM under. What that WM opens (`launch_seal`) links from
//! the same generation: its Browser, and the scope's app again as a window of the desktop.
#![forbid(unsafe_code)]

#[path = "../src/app_boot/desktop_beside.rs"]
pub mod desktop_beside;

use desktop_beside::{desktop_seal, launch_seal};
use makepad_os_core::jit_manifest::{
    overlay_hasher, pool_app_seal, pristine_pool_source_seal, receiver_cpu_features, seal_mismatch, PackIdentity,
    PoolApp, PoolSealInputs, PoolTarget, SealError, SealField, SourcePacks, POOL_PROFILE,
};
use makepad_os_core::pool_wire::recipe::AppSeal;

const RIGOL: PoolTarget = PoolTarget::Aarch64LinuxLlsc;

/// One app's seal from one image's inputs, as the producer publishes it and the resident expects it.
fn seal(app: &str, target: PoolTarget, host_abi: [u8; 32]) -> AppSeal {
    let inputs = PoolSealInputs {
        app, target, profile: POOL_PROFILE, cpu_features: receiver_cpu_features(target),
        packs: SourcePacks {
            base: PackIdentity { head: [1; 20], root: [2; 20], idx_trailer: [3; 40] },
            commercial: Some(PackIdentity { head: [4; 20], root: [5; 20], idx_trailer: [6; 40] }),
            apps: None,
        },
        std_digest: "std", cfgs: &["makepad_os"], binary: [7; 32], codegen_id: [8; 16], front_id: [9; 16],
        codegen_opts_hash: 10, host_abi, overlay_diff_sha256: overlay_hasher().finalize(),
    };
    pool_app_seal(&inputs, &pristine_pool_source_seal(&inputs).unwrap()).unwrap()
}

#[test]
fn the_wm_beside_the_scope_finds_the_record_a_dso_wm_generation_publishes() {
    // One host table for both apps (`AppTarget::rigol_dso()` and `rigol_wm()`).
    let table = [11; 32];
    let scope = seal("dso", RIGOL, table);
    let published = seal("wm", RIGOL, table);
    let derived = desktop_seal(RIGOL, &scope).unwrap();
    assert_eq!(derived, published);
    assert_eq!(seal_mismatch(&scope, &derived), Some(SealField::App), "only the app differs from the scope's");

    // A scope sealed with another host table than the generation's finds no WM there: the
    // receiver falls back to the WM's sources.
    let other_table = desktop_seal(RIGOL, &seal("dso", RIGOL, [12; 32])).unwrap();
    assert_eq!(seal_mismatch(&other_table, &published), Some(SealField::HostAbi));
}

#[test]
fn only_a_scope_on_the_rigol_derives_the_desktop() {
    let table = [11; 32];
    // The boot WM is the desktop itself: its children derive child seals, never this one.
    assert_eq!(desktop_seal(RIGOL, &seal("wm", RIGOL, table)), Err(SealError::UnsupportedPairing));
    // The LSE and x86 receivers never boot the scope.
    let scope = seal("dso", RIGOL, table);
    assert_eq!(desktop_seal(PoolTarget::Aarch64LinuxLse, &scope), Err(SealError::UnsupportedPairing));
    assert_eq!(desktop_seal(PoolTarget::X86_64Linux, &scope), Err(SealError::UnsupportedPairing));
    // CPU bits outside the LL/SC partition.
    let lse_bits = AppSeal { feature_flags: u64::from(receiver_cpu_features(PoolTarget::Aarch64LinuxLse)), ..scope };
    assert_eq!(desktop_seal(RIGOL, &lse_bits), Err(SealError::CpuFeatures));
}

#[test]
fn what_the_wm_beside_the_scope_opens_links_from_the_scopes_generation() {
    let table = [11; 32];
    let scope = seal("dso", RIGOL, table);
    assert_eq!(launch_seal(RIGOL, PoolApp::Wm, &scope), desktop_seal(RIGOL, &scope));
    // The Browser's record in a `dso-wm-browser` generation, derived from the WM's seal.
    let browser = PoolApp::child("browser").unwrap();
    let derived = launch_seal(RIGOL, browser, &scope).unwrap();
    assert_eq!(derived, seal("browser", RIGOL, table));
    assert_eq!(derived, browser.child_seal(RIGOL, &desktop_seal(RIGOL, &scope).unwrap()).unwrap());
    // The scope's app as a window: the one record the scope booted from, no second one.
    assert_eq!(launch_seal(RIGOL, PoolApp::Dso, &scope), Ok(scope));
}

#[test]
fn a_booted_wm_seals_its_children_itself_and_never_the_scope() {
    let table = [11; 32];
    let browser = PoolApp::child("browser").unwrap();
    for target in [RIGOL, PoolTarget::Aarch64LinuxLse, PoolTarget::X86_64Linux] {
        let wm = seal("wm", target, table);
        assert_eq!(launch_seal(target, browser, &wm), Ok(seal("browser", target, table)));
        for app in [PoolApp::Dso, PoolApp::Wm] {
            assert_eq!(launch_seal(target, app, &wm), Err(SealError::UnsupportedPairing));
        }
    }
}
