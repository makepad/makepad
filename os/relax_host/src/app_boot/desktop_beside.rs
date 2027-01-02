//! The desktop (the WM) beside the scope on the Rigol: when the host starts it after the scope's
//! first frame, and the seals the WM and what it opens link under from the scope's code pool
//! generation.
#![forbid(unsafe_code)]

use makepad_os_core::jit_manifest::{pool_app_digest, receiver_cpu_features, warm_apps, PoolApp, PoolTarget, SealError};
use makepad_os_core::pool_wire::recipe::AppSeal;
use std::sync::OnceLock;
use std::thread::Thread;
use std::time::{Duration, Instant};

/// How long the scope runs alone after its first frame before the desktop starts. The scope's
/// first frames and its remaining startup reads go first.
pub const SETTLE: Duration = Duration::from_millis(500);

/// How often the board is asked again without a [`Wake::changed`]: a monitor plugged in and Desk
/// Link's settings written by another program have no event here.
pub const LOOK: Duration = Duration::from_secs(5);

/// The thread that waits to start the desktop, and what ends its waits early.
pub struct Wake(OnceLock<Thread>);

impl Wake {
    pub const fn new() -> Self { Self(OnceLock::new()) }

    /// Something the wait depends on changed: it looks at once.
    pub fn changed(&self) {
        if let Some(waiter) = self.0.get() { waiter.unpark(); }
    }

    /// Sleeps until `from`, then until `ready` answers. It is asked again after each change, and
    /// each `look` without one.
    pub fn wait<T>(&self, from: Instant, look: Duration, mut ready: impl FnMut() -> Option<T>) -> T {
        let _ = self.0.set(std::thread::current());
        std::thread::sleep(from.saturating_duration_since(Instant::now()));
        loop {
            if let Some(answer) = ready() { return answer; }
            std::thread::park_timeout(look);
        }
    }
}

#[cfg(test)]
#[test]
fn the_desktop_wait_looks_when_something_changed() {
    static WAKE: Wake = Wake::new();
    let (looked, looks) = std::sync::mpsc::channel();
    let waiter = std::thread::spawn(move || {
        let mut left = 2;
        WAKE.wait(Instant::now(), Duration::from_secs(3600), || {
            left -= 1;
            looked.send(()).unwrap();
            (left == 0).then_some("ready")
        })
    });
    looks.recv().unwrap();
    WAKE.changed();
    assert_eq!(waiter.join().unwrap(), "ready", "without an hour's wait");
}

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
