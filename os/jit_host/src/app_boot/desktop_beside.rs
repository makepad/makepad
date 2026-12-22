//! The desktop (the WM) beside the scope on the Rigol: when the host starts it after the scope's
//! first frame, and the seals the WM and what it opens link under from the scope's code pool
//! generation.
#![forbid(unsafe_code)]

use makepad_os_core::jit_manifest::{pool_app_digest, receiver_cpu_features, warm_apps, PoolApp, PoolTarget, SealError};
use makepad_os_core::pool_wire::recipe::AppSeal;
use std::time::Duration;

/// How long the scope runs alone after its first frame before the desktop starts. The scope's
/// first frames and its remaining startup reads go first.
pub const SETTLE: Duration = Duration::from_millis(500);

/// The WM's seal in the scope's run: the scope's measured receiver, sources, ABI and profile under
/// the WM's app key, derived the way `PoolApp::child_seal` derives a WM child's. A `dso-wm`
/// generation (`jit-prewarm --app dso-wm`) seals both apps from one boot manifest and one host
/// table, so the WM's record carries exactly this seal. A scope-only generation holds no WM
/// record, and the WM then starts from source.
pub fn desktop_seal(target: PoolTarget, scope: &AppSeal) -> Result<AppSeal, SealError> {
    let apps = warm_apps(target);
    if !apps.contains(&PoolApp::Dso) || !apps.contains(&PoolApp::Wm)
        || scope.key.target_triple_digest != target.digest()
        || scope.key.app_id_digest != pool_app_digest(PoolApp::Dso.id()) {
        return Err(SealError::UnsupportedPairing);
    }
    if scope.feature_flags != u64::from(receiver_cpu_features(target)) {
        return Err(SealError::CpuFeatures);
    }
    let mut wm = *scope;
    wm.key.app_id_digest = pool_app_digest(PoolApp::Wm.id());
    Ok(wm)
}

/// The seal `app` links under in a run whose boot app is sealed `boot`. Beside a scope the WM's
/// seal comes from the scope's, its children's from the WM's, and a second window of the scope
/// links the record the scope itself booted from. In the WM's own run its children seal from it.
pub fn launch_seal(target: PoolTarget, app: PoolApp, boot: &AppSeal) -> Result<AppSeal, SealError> {
    if app != PoolApp::Dso && boot.key.app_id_digest != pool_app_digest(PoolApp::Dso.id()) {
        return app.child_seal(target, boot);
    }
    let wm = desktop_seal(target, boot)?;
    match app {
        PoolApp::Wm => Ok(wm),
        PoolApp::Dso => Ok(*boot),
        child => child.child_seal(target, &wm),
    }
}
