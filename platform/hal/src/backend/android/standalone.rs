//! A standalone app APK (`cargo makepad android build -p <app>`): its libmakepad.so is the app
//! itself, natively compiled, with this HAL in the same library. The app's `app_main!` exports
//! JNI_OnLoad and calls [`on_load`], which does what the makepad run host does for a packed app:
//! registers the shell's natives, sends stdout/stderr to logcat, and runs the app on its own
//! thread once the Activity exists (the APK's assets come from it).
use super::jni::{end_process, when_activity, ACTIVITIES_DESTROYED, ACTIVITY_READY, PROCESS_START};
use makepad_jni_sys::*;
use std::cell::RefCell;
use std::ffi::{c_char, c_int, c_void, CString};
use std::sync::atomic::Ordering;

#[link(name = "log")]
extern "C" {
    fn __android_log_write(prio: c_int, tag: *const c_char, text: *const c_char) -> c_int;
}
#[link(name = "android")]
extern "C" {
    fn AAssetManager_fromJava(env: *mut JNIEnv, assets: jobject) -> *mut c_void;
}
extern "C" {
    fn pipe(fds: *mut c_int) -> c_int;
    fn dup2(old: c_int, new: c_int) -> c_int;
    fn read(fd: c_int, buf: *mut c_void, n: usize) -> isize;
    fn close(fd: c_int) -> c_int;
    fn fflush(stream: *mut c_void) -> c_int;
    /// bionic, since API 21: copies `message` for the crash report of an abort that follows
    fn android_set_abort_message(message: *const c_char);
}

thread_local! {
    /// This thread's last panic as the hook saw it, message and place: a caught payload has no place.
    static LAST_PANIC: RefCell<Option<CString>> = const { RefCell::new(None) };
}

const TAG: &std::ffi::CStr = c"makepad";

fn log(text: &str) {
    if let Ok(t) = CString::new(text.replace('\0', " ")) {
        unsafe { __android_log_write(4, TAG.as_ptr(), t.as_ptr()) };
    }
}

/// stdout and stderr go nowhere in an Android app: a pipe on both, each line to logcat.
fn redirect_stdio() {
    unsafe {
        let mut fds = [0 as c_int; 2];
        if pipe(fds.as_mut_ptr()) != 0 {
            return;
        }
        dup2(fds[1], 1);
        dup2(fds[1], 2);
        close(fds[1]);
        let rd = fds[0];
        let _ = std::thread::Builder::new().name("makepad-logcat".into()).spawn(move || {
            let mut buf = vec![0u8; 8192];
            let mut line: Vec<u8> = Vec::new();
            loop {
                let n = read(rd, buf.as_mut_ptr().cast(), buf.len());
                if n <= 0 {
                    break;
                }
                for &b in &buf[..n as usize] {
                    if b == b'\n' {
                        log(&String::from_utf8_lossy(&line));
                        line.clear();
                    } else {
                        line.push(b);
                    }
                }
            }
        });
    }
}

/// The Activity's AssetManager as the HAL's asset source (kept for the life of the process).
unsafe fn set_assets(env: *mut JNIEnv, activity: jobject) -> Result<(), String> {
    let cls = ((**env).GetObjectClass.unwrap())(env, activity);
    let id = ((**env).GetMethodID.unwrap())(env, cls, c"getAssets".as_ptr(), c"()Landroid/content/res/AssetManager;".as_ptr());
    ((**env).DeleteLocalRef.unwrap())(env, cls);
    if id.is_null() {
        return Err("Activity.getAssets not found".into());
    }
    let assets = ((**env).CallObjectMethodA.unwrap())(env, activity, id, std::ptr::null());
    if assets.is_null() {
        return Err("Activity.getAssets returned null".into());
    }
    let global = ((**env).NewGlobalRef.unwrap())(env, assets);
    ((**env).DeleteLocalRef.unwrap())(env, assets);
    super::assets::set_manager(AAssetManager_fromJava(env, global));
    Ok(())
}

/// JNI_OnLoad of a standalone app: registers the natives and starts `app` once the Activity
/// is created; `activity_ready` gets a global reference to each Activity (the app-side Android state),
/// `process_start` the application Context when a component first starts in this process
/// (`MakepadNative.onProcessStart`: the Activity, or a background receiver, activity or job).
/// # Safety
/// Called by ART with its JavaVM, once per process.
pub unsafe fn on_load(vm: *mut c_void, app: fn(), activity_ready: unsafe fn(jobject), process_start: unsafe fn(*mut JNIEnv, jobject)) -> jint {
    let vm = vm as *mut JavaVM;
    let mut env: *mut JNIEnv = std::ptr::null_mut();
    if ((**vm).GetEnv.unwrap())(vm, &mut env as *mut _ as _, JNI_VERSION_1_6) != 0 {
        return JNI_ERR;
    }
    redirect_stdio();
    std::panic::set_hook(Box::new(|info| {
        log(&format!("panic: {info}"));
        log(&format!("{}", std::backtrace::Backtrace::force_capture()));
        // `try_with`: a thread may panic while its thread-locals are being dropped
        let _ = LAST_PANIC.try_with(|last| last.replace(CString::new(info.to_string().replace('\0', " ")).ok()));
    }));
    let class = ((**env).FindClass.unwrap())(env, c"dev/makepad/android/MakepadNative".as_ptr());
    if class.is_null() {
        log("no dev.makepad.android.MakepadNative class");
        return JNI_ERR;
    }
    let result = super::register_natives(env, class);
    ((**env).DeleteLocalRef.unwrap())(env, class);
    match result {
        Ok(pending) if pending.is_empty() => {}
        Ok(pending) => log(&format!("natives no HAL module owns: {}", pending.join(", "))),
        Err(error) => {
            log(&format!("HAL registration failed: {error}"));
            return JNI_ERR;
        }
    }
    let _ = ACTIVITY_READY.set(activity_ready);
    let _ = PROCESS_START.set(process_start);
    // The app runs on a thread of its own, so its thread-locals are dropped before this thread
    // ends the process.
    let spawned = std::thread::Builder::new().name("makepad-host".into()).spawn(move || {
        let destroyed = ACTIVITIES_DESTROYED.load(Ordering::Acquire);
        let run = std::thread::Builder::new().name("makepad-app".into()).stack_size(16 << 20).spawn(move || {
            // The Activity's onCreate registers it right after loading this library; a process a
            // background component started waits here until the person opens the app.
            // SAFETY: `when_activity` hands over this thread's `env` and a local Activity reference
            // that lives through the call
            match when_activity(|env, activity| unsafe { set_assets(env, activity) }) {
                Some(Ok(())) => {}
                Some(Err(error)) => log(&format!("APK assets: {error}")),
                None => log("APK assets: no JNI environment for the app thread"),
            }
            // Without its app thread the Activity would stay up, frozen: end as a crash, which
            // Android shows and reports with the panic's message.
            if std::panic::catch_unwind(app).is_err() {
                if let Some(message) = LAST_PANIC.take() {
                    // SAFETY: `message` is NUL-terminated and outlives the call, which copies it
                    unsafe { android_set_abort_message(message.as_ptr()) };
                }
                std::process::abort();
            }
        });
        match run.map(|thread| thread.join()) {
            Ok(Ok(())) => {}
            // a panic before the app started, which the panic hook logged
            Ok(Err(_)) => return,
            Err(error) => {
                log(&format!("cannot start the app thread: {error}"));
                return;
            }
        }
        // The app ended (Back finished its Activity, or it quit), so the process ends too. `_exit`
        // skips the static destructors, which HWUI's threads may still be using.
        log("the app returned; ending the process");
        crate::Hal::global().before_exit();
        let _ = std::io::Write::flush(&mut std::io::stdout());
        unsafe { fflush(std::ptr::null_mut()) };
        end_process(destroyed)
    });
    if let Err(error) = spawned {
        log(&format!("cannot start the app's host thread: {error}"));
        return JNI_ERR;
    }
    JNI_VERSION_1_6
}
