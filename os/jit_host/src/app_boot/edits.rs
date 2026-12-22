//! The boot app's edit service: source patches from the network for an app the person edits
//! on the device (`AppTarget::supervised_edits`; `dho900-img ota patch`).
//!
//! A patch names a file under `/src` and brings its new text. The service applies it to the
//! running app as one live-reload transaction, and keeps it in the store's edits
//! (`/overlay/src`) only when it compiles, so a broken edit never reaches the next launch. The
//! answer's status says what became of the patch, and its text has the compiler's words:
//! - `Ok`: patched; it runs now, and at the next launch;
//! - `Refused`: it does not compile; nothing changed and nothing was saved;
//! - `Saved`: kept for the next launch, because the running app cannot take it live, or is
//!   not running (then nothing compiled it).

use super::*;
use crate::patch_srv;
use makepad_os_core::abi::OTA_PATCH_REPLY_TEXT_MAX;
use makepad_os_core::ota::OtaStatus;
use makepad_os_core::ota_patch::edit_path;
use relax_compiler::reload::{self, Edit, Rung};
use std::io::Write as _;
use std::sync::atomic::AtomicUsize;

/// The app's unit once it runs (`set_app_unit`).
static APP_UNIT: AtomicUsize = AtomicUsize::new(0);

/// The app's unit runs from now on: for the JIT, the run, and its edits.
///
/// # Safety
/// `up` is leaked for the device's lifetime.
pub(super) unsafe fn set_app_unit(pal: &'static KernelPalTable, up: *mut Unit, target: &AppTarget) {
    // SAFETY: the caller's.
    unsafe {
        jit::set_runtime_unit(up);
        relax_compiler::run::set_running_unit(up);
    }
    APP_UNIT.store(up as usize, Ordering::Release);
    if target.supervised_edits { start(pal); }
}

/// Starts the service, once: from then on the responder queues patches for it. An app that
/// never runs starts it when it ends, so a fix can still be sent.
pub(super) fn start(pal: &'static KernelPalTable) {
    static START: Once = Once::new();
    START.call_once(|| {
        if pal.version < 25 {
            println!("[edits] this kernel (PAL {}) does not answer source patches", pal.version);
            return;
        }
        let spawned = std::thread::Builder::new().name("edit-service".into()).stack_size(8 << 20).spawn(move || serve(pal));
        if let Err(e) = spawned { println!("[edits] not started: {e}"); }
    });
}

fn serve(pal: &'static KernelPalTable) {
    let mut seq = 0;
    loop {
        let (meta, payload) = match patch_srv::next_patch(pal, &mut seq, None, || false) {
            Ok(Some(patch)) => patch,
            Ok(None) => continue,
            Err(why) => {
                println!("[edits] {why}; asking again in a second");
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
        };
        let started = Instant::now();
        let (status, text) = match patch_srv::split_polled(&payload) {
            Ok((path, source)) => std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| edit(path, source)))
                .unwrap_or_else(|_| (OtaStatus::InternalError, format!("{path}: the edit service panicked; nothing was saved"))),
            Err(why) => (OtaStatus::BadPayload, why.to_string()),
        };
        println!("[edits] {status:?} in {} ms: {}", started.elapsed().as_millis(), text.lines().next().unwrap_or(""));
        let text = clip(&text);
        let rc = (pal.ota_patch_reply)(&meta, status as u16, text.as_ptr(), text.len());
        if rc < 0 {
            println!("[edits] the answer was not sent: error {}", -rc);
        }
    }
}

fn edit(path: &str, source: &[u8]) -> (OtaStatus, String) {
    if let Err(why) = edit_path(path) {
        return (OtaStatus::BadPayload, format!("{path}: {why}"));
    }
    if std::str::from_utf8(source).is_err() {
        return (OtaStatus::BadPayload, format!("{path}: the text is not UTF-8"));
    }
    let up = APP_UNIT.load(Ordering::Acquire) as *mut Unit;
    if up.is_null() || app_ended() {
        return save(path, source, "the app is not running, so nothing compiled it");
    }
    // A pooled launch attaches its front on demand: the edit waits for it.
    // SAFETY: the published unit lives for the device's lifetime.
    let hydrate = owner::call(owner::Class::Program, || unsafe { (*up).hydrate.clone() });
    if let Err(why) = hydrate.wait_ready_for_compile(false, app_ended) {
        return save(path, source, &format!("the running app has no front to compile it with ({why})"));
    }
    // SAFETY: as above; the owner serializes reads of the program's tables.
    let file = owner::call(owner::Class::Program, || unsafe { (*up).prog.file_paths.iter().rposition(|p| p == path) });
    let Some(file) = file else { return save(path, source, "no running code reads this file yet") };
    let edit = Edit { file: file as u32, path: path.to_string(), src: source.to_vec() };
    // SAFETY: the pinned running unit; reload serializes its transactions.
    let outcome = unsafe { reload::apply_update(up, vec![edit]) };
    let lines = outcome.lines.join("\n");
    match outcome.rung {
        Rung::Refuse => (OtaStatus::Refused, format!("{path} does not compile; nothing changed and nothing was saved\n{lines}")),
        Rung::Restart => save(path, source, &format!("the running app cannot take it live\n{lines}")),
        Rung::Patch => match persist(path, source) {
            Ok(()) => (OtaStatus::Ok, format!("{path}: patched live ({} items changed); saved for the next launch\n{lines}", outcome.changed)),
            Err(why) => (OtaStatus::InternalError, format!("{path}: patched live, but not saved ({why}): the next launch runs the old text\n{lines}")),
        },
    }
}

/// Keeps the edit for the app's next launch.
fn save(path: &str, source: &[u8], why: &str) -> (OtaStatus, String) {
    match persist(path, source) {
        Ok(()) => (OtaStatus::Saved, format!("{path}: saved; it runs from the app's next launch (reboot the device): {why}")),
        Err(e) => (OtaStatus::InternalError, format!("{path}: not saved ({e}): {why}")),
    }
}

/// Writes the edit through the store's source layer: `/overlay/src/<rel>` from now on, also for
/// this run's later reads (a deferred module's first load).
fn persist(path: &str, source: &[u8]) -> std::io::Result<()> {
    let mut file = std::fs::File::create(path)?;
    file.write_all(source)?;
    file.sync_all()
}

/// The answer's text as the PAL takes it: at most `OTA_PATCH_REPLY_TEXT_MAX` bytes, cut at a
/// character.
fn clip(text: &str) -> &str {
    &text[..text.floor_char_boundary(OTA_PATCH_REPLY_TEXT_MAX)]
}
