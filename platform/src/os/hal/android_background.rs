//! The app's Rust run by Android components other than its Activity: `MakepadReceiver`
//! (broadcasts), `MakepadIntentActivity` (an intent that must start an activity) and
//! `MakepadJobService` (scheduled jobs), through `MakepadBackground` on the Java side. Each
//! intent or job goes to the handler the app registered in makepad-android-state. The Activity
//! hands its own intents over the same way.
//!
//! Java holds ids, never pointers: the work and job tables here map an id to its state. Ids are
//! never reused, and an id Java hands back after its entry is gone (a late or repeated call)
//! finds nothing and does nothing. No table lock is held while app code or Java runs.

use crate::cx::Cx;
use makepad_android_state::{JobHandle, KeepAliveHandle, RawIntent, RawJob};
use makepad_jni_sys::{self as jni_sys, jlong, registration as reg, JNIEnv};
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Once, OnceLock, PoisonError};

/// `MakepadBackground.SOURCE_*`: what delivered an intent.
const SOURCE_RECEIVER: jni_sys::jint = 0;
const SOURCE_ACTIVITY: jni_sys::jint = 1;
const SOURCE_MAIN_ACTIVITY: jni_sys::jint = 2;

/// The `MakepadBackground` class (a global reference) and the static methods Rust calls on it.
struct BackgroundClass {
    class: usize,
    release_work: usize,
    finish_job: usize,
}

static BACKGROUND_CLASS: OnceLock<BackgroundClass> = OnceLock::new();

/// The next id for a work or a job: nonzero, and never handed out twice.
static NEXT_ID: AtomicI64 = AtomicI64::new(1);
static WORKS: Mutex<BTreeMap<jlong, Arc<Work>>> = Mutex::new(BTreeMap::new());
static JOBS: Mutex<BTreeMap<jlong, Arc<Job>>> = Mutex::new(BTreeMap::new());

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn next_id() -> jlong {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

/// The process started (`MakepadNative.onProcessStart`, from whichever component Android started
/// first): logging, the application Context for makepad-android-state, then the app's
/// `AppMain::init_process`.
/// # Safety
/// `env` is the calling thread's JNI environment and `app_context` a live local or global
/// reference to the application `Context` (or null).
pub(crate) unsafe fn process_start(env: *mut JNIEnv, app_context: jni_sys::jobject) {
    static LOG: Once = Once::new();
    LOG.call_once(Cx::init_log);
    // SAFETY: `env` and `app_context` as this fn's contract says; the global reference is never
    // deleted, as the setter asks
    if !app_context.is_null() && makepad_android_state::get_application_context().is_null() {
        if let Some(set) = makepad_android_state::get_application_context_setter_fn() {
            let global = ((**env).NewGlobalRef.unwrap())(env, app_context);
            if !global.is_null() {
                set(global);
            }
        }
    }
    crate::app_main::run_init_process();
}

/// Registers the background natives `MakepadBackground` declares, and keeps the class for the
/// calls back into it. An APK without the class has no background components.
/// # Safety
/// `env` is the calling thread's JNI environment (JNI_OnLoad's).
pub(crate) unsafe fn register_natives(env: *mut JNIEnv) -> Result<(), String> {
    // SAFETY: `env` as this fn's contract says; the class name is a NUL-terminated literal, and the
    // local class reference is deleted once
    let class = ((**env).FindClass.unwrap())(env, c"dev/makepad/android/MakepadBackground".as_ptr());
    if class.is_null() {
        clear_exception(env);
        return Err("no dev.makepad.android.MakepadBackground class".into());
    }
    let result = register_on(env, class);
    clear_exception(env);
    ((**env).DeleteLocalRef.unwrap())(env, class);
    result
}

/// # Safety
/// `env` is the calling thread's JNI environment and `class` a live reference to `MakepadBackground`.
unsafe fn register_on(env: *mut JNIEnv, class: jni_sys::jclass) -> Result<(), String> {
    let get_static = (**env).GetStaticMethodID.unwrap();
    let release_work = get_static(env, class, c"releaseWork".as_ptr(), c"(J)V".as_ptr());
    let finish_job = get_static(env, class, c"finishJob".as_ptr(), c"(JZ)V".as_ptr());
    if release_work.is_null() || finish_job.is_null() {
        return Err("MakepadBackground lacks releaseWork(J)V or finishJob(JZ)V".into());
    }
    // SAFETY: each fn's signature is the JNI one of its descriptor (`JNIEnv*`, `jclass`, then the
    // arguments), and `reg::register` checks every descriptor against the one Java declares
    let table: [(&str, &str, *mut c_void); 6] = [
        ("nativeOnIntent", "(Landroid/content/Intent;I)J", on_intent as *mut c_void),
        ("nativeOnWorkExpiring", "(J)V", on_work_expiring as *mut c_void),
        ("nativeDropWork", "(J)V", drop_work as *mut c_void),
        ("nativeOnJobStart", "(I)J", on_job_start as *mut c_void),
        ("nativeOnJobStopping", "(J)Z", on_job_stopping as *mut c_void),
        ("nativeDropJob", "(J)V", drop_job as *mut c_void),
    ];
    let natives = reg::reflect(env, class)?;
    let missing = reg::register(env, class, &natives, |name, sig| {
        let Some((_, expected, ptr)) = table.iter().find(|(n, _, _)| *n == name) else { return Ok(None) };
        if sig != *expected {
            return Err(format!("MakepadBackground.{name}: expected {expected}, reflected {sig}"));
        }
        Ok(Some(*ptr))
    })?;
    if !missing.is_empty() {
        return Err(format!("MakepadBackground natives Rust does not know: {}", missing.join(", ")));
    }
    let global = ((**env).NewGlobalRef.unwrap())(env, class);
    if global.is_null() {
        return Err("no global reference to MakepadBackground".into());
    }
    let background = BackgroundClass { class: global as usize, release_work: release_work as usize, finish_job: finish_job as usize };
    if BACKGROUND_CLASS.set(background).is_err() {
        ((**env).DeleteGlobalRef.unwrap())(env, global);
    }
    Ok(())
}

/// Calls a static method of `MakepadBackground` from any thread: the thread is attached for the
/// call when the VM does not know it. A Java exception already pending on the thread is set
/// aside for the call and thrown again after it.
fn call_background(method: impl FnOnce(&BackgroundClass) -> usize, args: &[jni_sys::jvalue]) {
    let Some(background) = BACKGROUND_CLASS.get() else { return };
    let vm = makepad_android_state::get_java_vm();
    if vm.is_null() {
        return;
    }
    // SAFETY: `vm` is the process's JavaVM, `env` is this thread's environment while attached,
    // and the class and static method ids stay valid through the global class reference.
    unsafe {
        let mut env: *mut JNIEnv = std::ptr::null_mut();
        let known = ((**vm).GetEnv.unwrap())(vm, &mut env as *mut *mut JNIEnv as *mut *mut c_void, jni_sys::JNI_VERSION_1_6) == 0;
        if !known && ((**vm).AttachCurrentThread.unwrap())(vm, &mut env, std::ptr::null_mut()) != 0 {
            crate::error!("Android: cannot attach a thread to call MakepadBackground");
            return;
        }
        let pending = ((**env).ExceptionOccurred.unwrap())(env);
        if !pending.is_null() {
            ((**env).ExceptionClear.unwrap())(env);
        }
        ((**env).CallStaticVoidMethodA.unwrap())(env, background.class as jni_sys::jclass, method(background) as jni_sys::jmethodID, args.as_ptr());
        clear_exception(env);
        if !pending.is_null() {
            ((**env).Throw.unwrap())(env, pending);
            ((**env).DeleteLocalRef.unwrap())(env, pending);
        }
        if !known {
            ((**vm).DetachCurrentThread.unwrap())(vm);
        }
    }
}

/// Logs and clears a pending Java exception.
/// # Safety
/// `env` is the calling thread's JNI environment.
unsafe fn clear_exception(env: *mut JNIEnv) {
    if ((**env).ExceptionCheck.unwrap())(env) != 0 {
        ((**env).ExceptionDescribe.unwrap())(env);
        ((**env).ExceptionClear.unwrap())(env);
    }
}

/// A native's body: a panic stops at the boundary (it must not unwind into Java) and answers
/// `fallback`.
fn guarded<R>(what: &str, fallback: R, body: impl FnOnce() -> R) -> R {
    catch_unwind(AssertUnwindSafe(body)).unwrap_or_else(|_| {
        crate::error!("Android: {what} panicked");
        fallback
    })
}

/// The callbacks waiting for one notice from Android (an expiry, a stop).
#[derive(Default)]
struct OsCallbacks {
    fired: bool,
    waiting: Vec<Box<dyn FnOnce() + Send>>,
}

impl OsCallbacks {
    /// Keeps `f` for the notice; hands it back when the notice already came.
    fn add(&mut self, f: Box<dyn FnOnce() + Send>) -> Option<Box<dyn FnOnce() + Send>> {
        if self.fired {
            return Some(f);
        }
        self.waiting.push(f);
        None
    }

    /// The notice came: the callbacks to run (once).
    fn fire(&mut self) -> Vec<Box<dyn FnOnce() + Send>> {
        self.fired = true;
        std::mem::take(&mut self.waiting)
    }
}

fn run_callbacks(callbacks: Vec<Box<dyn FnOnce() + Send>>, what: &str) {
    for callback in callbacks {
        if catch_unwind(AssertUnwindSafe(callback)).is_err() {
            crate::error!("Android: a {what} callback panicked");
        }
    }
}

/// A broadcast's work the process is kept alive for, until the app drops its [`KeepAlive`].
struct Work {
    id: jlong,
    released: AtomicBool,
    expiring: Mutex<OsCallbacks>,
}

/// The app's hold on a [`Work`]: exactly one per work, so Java hears its release once.
struct KeepAlive(Arc<Work>);

impl KeepAliveHandle for KeepAlive {
    fn on_expiring(&self, f: Box<dyn FnOnce() + Send>) {
        let late = lock(&self.0.expiring).add(f);
        if let Some(f) = late {
            f();
        }
    }
}

impl Drop for KeepAlive {
    fn drop(&mut self) {
        self.0.released.store(true, Ordering::Release);
        call_background(|background| background.release_work, &[jni_sys::jvalue { j: self.0.id }]);
    }
}

/// A started job, until Java drops it after the app finished it.
struct Job {
    id: jlong,
    state: Mutex<JobState>,
}

#[derive(Default)]
struct JobState {
    /// Finished, with whether Android should schedule the job again.
    finished: Option<bool>,
    stopping: OsCallbacks,
}

impl Job {
    /// Tells Java the job is done; only the first call counts.
    fn finish(&self, retry: bool) {
        {
            let mut state = lock(&self.state);
            if state.finished.is_some() {
                return;
            }
            state.finished = Some(retry);
        }
        call_background(|background| background.finish_job, &[jni_sys::jvalue { j: self.id }, jni_sys::jvalue { z: retry as jni_sys::jboolean }]);
    }
}

/// The app's handle on a running [`Job`].
struct RunningJob(Arc<Job>);

impl JobHandle for RunningJob {
    fn on_stopping(&self, f: Box<dyn FnOnce() + Send>) {
        let late = lock(&self.0.state).stopping.add(f);
        if let Some(f) = late {
            f();
        }
    }

    fn finish(self: Box<Self>, retry: bool) {
        self.0.finish(retry);
    }
}

impl Drop for RunningJob {
    fn drop(&mut self) {
        self.0.finish(true);
    }
}

/// The intent's action, `None` without one.
/// # Safety
/// `env` is the calling thread's JNI environment, `intent` a live `Intent` reference or null.
unsafe fn intent_action(env: *mut JNIEnv, intent: jni_sys::jobject) -> Option<String> {
    if intent.is_null() {
        return None;
    }
    let action = reg::object(env, intent, c"getAction", c"()Ljava/lang/String;", &[]);
    clear_exception(env);
    if action.is_null() {
        return None;
    }
    let text = reg::string(env, action);
    ((**env).DeleteLocalRef.unwrap())(env, action);
    Some(text)
}

/// `MakepadBackground.nativeOnIntent`: runs the action's handler. For a broadcast whose handler
/// kept its keep-alive, the work's id (Java holds the broadcast until its release), else 0.
unsafe extern "system" fn on_intent(env: *mut JNIEnv, _: jni_sys::jclass, intent: jni_sys::jobject, source: jni_sys::jint) -> jlong {
    // SAFETY: ART calls this native with the thread's live `env` and a local Intent reference that
    // lives through the call; the handler gets both for the call only (`RawIntent`)
    guarded("an intent", 0, || unsafe {
        let keeps_alive = match source {
            SOURCE_RECEIVER => true,
            SOURCE_ACTIVITY | SOURCE_MAIN_ACTIVITY => false,
            _ => return 0,
        };
        let Some(action) = intent_action(env, intent) else { return 0 };
        let Some(handler) = makepad_android_state::get_intent_handler(&action) else {
            // the app can take the main activity's intents as `Event::AppOpen` instead
            if source != SOURCE_MAIN_ACTIVITY {
                crate::warning!("Android: no handler for intent action {action:?} (makepad_android_state::register_intent_handler)");
            }
            return 0;
        };
        let work = keeps_alive.then(|| Arc::new(Work { id: next_id(), released: AtomicBool::new(false), expiring: Mutex::default() }));
        let raw = RawIntent {
            env,
            intent,
            keep_alive: work.clone().map(|work| Box::new(KeepAlive(work)) as Box<dyn KeepAliveHandle>),
        };
        if catch_unwind(AssertUnwindSafe(|| handler(raw))).is_err() {
            crate::error!("Android: the handler for intent action {action:?} panicked");
        }
        clear_exception(env);
        // a keep-alive dropped from here on is released on Java's main thread, after this
        // broadcast's entry is there
        match work {
            Some(work) if !work.released.load(Ordering::Acquire) => {
                let id = work.id;
                lock(&WORKS).insert(id, work);
                id
            }
            _ => 0,
        }
    })
}

/// `MakepadBackground.nativeOnWorkExpiring`: Android stops keeping the process alive for work `id`.
unsafe extern "system" fn on_work_expiring(_: *mut JNIEnv, _: jni_sys::jclass, id: jlong) {
    // SAFETY: no JNI call; `id` is only a table key, which a stale one misses
    guarded("a work expiry", (), || {
        let work = lock(&WORKS).get(&id).cloned();
        if let Some(work) = work {
            let callbacks = lock(&work.expiring).fire();
            run_callbacks(callbacks, "keep-alive expiry");
        }
    })
}

/// `MakepadBackground.nativeDropWork`: Java let go of work `id` (after its release).
unsafe extern "system" fn drop_work(_: *mut JNIEnv, _: jni_sys::jclass, id: jlong) {
    // SAFETY: no JNI call; `id` is only a table key, which a stale one misses
    guarded("a work drop", (), || {
        let removed = lock(&WORKS).remove(&id);
        drop(removed);
    })
}

/// `MakepadBackground.nativeOnJobStart`: runs the job id's handler. The job's id (Java holds the
/// job until the app finishes it), or 0 when no handler takes it.
unsafe extern "system" fn on_job_start(env: *mut JNIEnv, _: jni_sys::jclass, job_id: jni_sys::jint) -> jlong {
    // SAFETY: ART calls this native with the thread's live `env`
    guarded("a job start", 0, || unsafe {
        let Some(handler) = makepad_android_state::get_job_handler(job_id) else {
            crate::warning!("Android: no handler for job id {job_id} (makepad_android_state::register_job_handler)");
            return 0;
        };
        let job = Arc::new(Job { id: next_id(), state: Mutex::default() });
        lock(&JOBS).insert(job.id, job.clone());
        let raw = RawJob { job_id, handle: Box::new(RunningJob(job.clone())) };
        if catch_unwind(AssertUnwindSafe(|| handler(raw))).is_err() {
            crate::error!("Android: the handler for job id {job_id} panicked");
        }
        clear_exception(env);
        job.id
    })
}

/// `MakepadBackground.nativeOnJobStopping`: Android stops job `id` before it finished. Whether to
/// schedule it again: the app's answer when it already finished, else yes.
unsafe extern "system" fn on_job_stopping(_: *mut JNIEnv, _: jni_sys::jclass, id: jlong) -> jni_sys::jboolean {
    // SAFETY: no JNI call; `id` is only a table key, which a stale one misses
    guarded("a job stop", 0, || {
        let Some(job) = lock(&JOBS).get(&id).cloned() else { return 0 };
        let callbacks = {
            let mut state = lock(&job.state);
            if let Some(retry) = state.finished {
                return retry as jni_sys::jboolean;
            }
            state.stopping.fire()
        };
        run_callbacks(callbacks, "job stop");
        1
    })
}

/// `MakepadBackground.nativeDropJob`: Java let go of job `id` (after its finish).
unsafe extern "system" fn drop_job(_: *mut JNIEnv, _: jni_sys::jclass, id: jlong) {
    // SAFETY: no JNI call; `id` is only a table key, which a stale one misses
    guarded("a job drop", (), || {
        let removed = lock(&JOBS).remove(&id);
        drop(removed);
    })
}
