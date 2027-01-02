//! The boot app's edit service: source patches from the network for an app the person edits
//! on the device (`AppTarget::supervised_edits`; `dho900-img ota patch`).
//!
//! A patch names a file under `/src` and brings its new text. The service applies it to the
//! running app as one live-reload transaction, or restarts the app in place with it
//! (`supervisor`), and keeps it in the store's edits (`/overlay/src`) only when it compiles, so a
//! broken edit never reaches the next launch. The answer's status says what became of the patch,
//! and its text has the compiler's words and the time each step took:
//! - `Ok`: it runs now, and at the next launch;
//! - `Refused`: it does not compile, or the app ended with it; nothing was saved;
//! - `Saved`: kept, but the running app does not have it: it needs a boot that compiles from
//!   sources, or no running code reads the file.
//!
//! The same queue brings the app's controls (`AppControl`): its status, and a restart in place.

use super::*;
use crate::patch_srv;
use makepad_os_core::abi::OTA_PATCH_REPLY_TEXT_MAX;
use makepad_os_core::ota::OtaStatus;
use makepad_os_core::ota_patch::{edit_path, AppControl};
use relax_compiler::reload::{self, Rung};
use std::sync::atomic::AtomicUsize;

/// The app's unit once it runs (`set_app_unit`).
static APP_UNIT: AtomicUsize = AtomicUsize::new(0);

/// The app's unit runs from now on: for the JIT, the run, and its edits.
///
/// # Safety
/// `up` is leaked for the device's lifetime.
pub(super) unsafe fn set_app_unit(up: *mut Unit) {
    // SAFETY: the caller's.
    unsafe {
        jit::set_runtime_unit(up);
        relax_compiler::run::set_running_unit(up);
    }
    APP_UNIT.store(up as usize, Ordering::Release);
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
    // Someone waits for each answer: the links and compiles run on the big cores.
    set_hydration_interactive(pal);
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
            Ok((path, source)) => std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| serve_one(pal, path, source)))
                .unwrap_or_else(|_| (OtaStatus::InternalError, format!("{path}: the edit service panicked; `app-status` says what runs"))),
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

/// One request: a file's new text, or a control of the app itself.
fn serve_one(pal: &'static KernelPalTable, name: &str, body: &[u8]) -> (OtaStatus, String) {
    match AppControl::decode(name, body) {
        None => edit(name, body),
        Some(Err(why)) => (OtaStatus::BadPayload, format!("{name}: {why}")),
        Some(Ok(AppControl::Status)) => (OtaStatus::Ok, supervisor::status(pal)),
        Some(Ok(AppControl::Restart { pristine, clear_overlay })) => match supervisor::restart_app(pristine, clear_overlay) {
            Ok(text) => (OtaStatus::Ok, text),
            Err(why) => (OtaStatus::Refused, why),
        },
    }
}

fn edit(path: &str, source: &[u8]) -> (OtaStatus, String) {
    if let Err(why) = edit_path(path) {
        return (OtaStatus::BadPayload, format!("{path}: {why}"));
    }
    if std::str::from_utf8(source).is_err() {
        return (OtaStatus::BadPayload, format!("{path}: the text is not UTF-8"));
    }
    use supervisor::Edited;
    let (status, text) = match if supervisor::is_active() { supervisor::edit(path, source) } else { edit_compiled(path, source) } {
        Edited::Live(text) => (OtaStatus::Ok, text),
        Edited::Refused(text) => (OtaStatus::Refused, text),
        Edited::Stored(text) => (OtaStatus::Saved, text),
        Edited::Unsaved(text) => (OtaStatus::InternalError, format!("not saved: {text}")),
    };
    (status, format!("{path}: {text}"))
}

/// An edit of an app that was compiled at this boot: live, or for the next boot.
fn edit_compiled(path: &str, source: &[u8]) -> supervisor::Edited {
    use supervisor::Edited;
    let up = APP_UNIT.load(Ordering::Acquire) as *mut Unit;
    if up.is_null() || app_ended() {
        return supervisor::keep(path, source, "the app is not running, so nothing compiled it");
    }
    let mut at = Instant::now();
    // SAFETY: the published unit lives for the device's lifetime.
    let hydrate = owner::call(owner::Class::Program, || unsafe { (*up).hydrate.clone() });
    if let Err(why) = hydrate.wait_ready_for_compile(false, app_ended) {
        return supervisor::keep(path, source, &format!("the running app has no front to compile it with ({why})"));
    }
    let waited = supervisor::lap(&mut at);
    let edits = supervisor::edits_for(up, &[(path.to_string(), source.to_vec())]);
    if edits[0].file == u32::MAX { return supervisor::keep_cold(path, source, "no running code reads this file"); }
    // SAFETY: the pinned running unit; reload serializes its transactions.
    let outcome = unsafe { reload::apply_update(up, edits) };
    let compiled = supervisor::lap(&mut at);
    let lines = outcome.lines.join("\n");
    match outcome.rung {
        Rung::Refuse => Edited::Refused(format!("does not compile; nothing changed and nothing was saved\n{lines}")),
        Rung::Restart => supervisor::keep(path, source, &format!("the running app cannot take it live\n{lines}")),
        Rung::Patch => match shim::store_source_edit(path, source) {
            Ok(()) => Edited::Live(format!("patched live ({} items changed): hydrate wait {waited:.0} + compile and reload {compiled:.0} + save {:.0} ms\n{lines}",
                outcome.changed, supervisor::lap(&mut at))),
            Err(e) => Edited::Unsaved(format!("error {e}; patched live, so the next launch runs the old text\n{lines}")),
        },
    }
}

/// The answer's text as the PAL takes it: at most `OTA_PATCH_REPLY_TEXT_MAX` bytes, cut at a
/// character.
fn clip(text: &str) -> &str {
    &text[..text.floor_char_boundary(OTA_PATCH_REPLY_TEXT_MAX)]
}
