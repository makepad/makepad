//! The crate responsible for holding Makepad's Android-specific context states.
//!
//! These three states are:
//! 1. The JavaVM instance initialized by the JNI layer.
//!   * This cannot be set by foreign code outside this crate,
//!     as it is only ever set once during the lifetime of the app process.
//! 2. The current Makepad Activity instance.
//!   * This *can* be set by foreign code outside this crate,
//!     as the underlying Android platform may tear down and reconstruct
//!     the activity instance multiple times during the app's lifetime.
//!   * However, for safety reasons, we only permit a single caller
//!     to obtain the private "set_activity" function, which ensures that
//!     only the internal Makepad framework can set the activity instance.
//! 3. The app's Application context.
//!   * This exists in every process of the app, including one that Android
//!     started for a broadcast or a job and that never shows an Activity.
//!   * Like the activity, only the internal Makepad framework can set it.
//!
//! This crate also routes the intents and jobs that Makepad's Android components
//! receive to the handlers that other crates register for them.
//!
//! ## Usage
//! You probably want to use the [`robius-android-env`] crate instead of
//! using this crate directly.
//!
//! External users of this crate should only care about these functions:
//! 1. [`get_java_vm()`]: returns a pointer to the JavaVM instance,
//!    through which you can obtain the JNI environment.
//! 2. [`get_activity()`]: returns a pointer to the current Makepad Activity instance.
//! 3. [`get_application_context()`]: returns a pointer to the app's Application context,
//!    which works in a process that has no Activity.
//! 4. [`register_intent_handler()`] and [`register_job_handler()`]: route the intents
//!    and jobs that Makepad's components receive to your handler. A crate targets those
//!    components by the class names in [`INTENT_RECEIVER_CLASS`], [`INTENT_ACTIVITY_CLASS`]
//!    and [`JOB_SERVICE_CLASS`].
//!
//! The other functions are intended for Makepad-internal use only,
//! and will not be useful for external users.
//!
//! [`robius-android-env`]: https://github.com/project-robius/robius-android-env

use std::sync::{
    atomic::{AtomicPtr, Ordering},
    Arc, Mutex, PoisonError,
};
use makepad_jni_sys as jni_sys;

static ACTIVITY: AtomicPtr<jni_sys::_jobject> = AtomicPtr::new(std::ptr::null_mut());
static mut VM: *mut jni_sys::JavaVM = std::ptr::null_mut();
static APPLICATION_CONTEXT: AtomicPtr<jni_sys::_jobject> = AtomicPtr::new(std::ptr::null_mut());

static SET_ACTIVITY_FN: Mutex<Option<unsafe fn(jni_sys::jobject)>> = {
    unsafe fn set_activity(activity: jni_sys::jobject) {
        ACTIVITY.store(activity, Ordering::Release);
    }

    std::sync::Mutex::new(Some(set_activity))
};

static SET_APPLICATION_CONTEXT_FN: Mutex<Option<unsafe fn(jni_sys::jobject)>> = {
    unsafe fn set_application_context(application_context: jni_sys::jobject) {
        APPLICATION_CONTEXT.store(application_context, Ordering::Release);
    }

    std::sync::Mutex::new(Some(set_application_context))
};

static INTENT_HANDLERS: Mutex<Vec<(&'static str, IntentHandler)>> = Mutex::new(Vec::new());
static JOB_HANDLERS: Mutex<Vec<(i32, JobHandler)>> = Mutex::new(Vec::new());

/// Returns a function that can be used to set the current Makepad Activity instance.
///
/// This will return `Some` only once, which guarantees that only the
/// internal Makepad framework can obtain the function to set the activity instance.
#[doc(hidden)]
pub fn get_activity_setter_fn() -> Option<unsafe fn(jni_sys::jobject)> {
    SET_ACTIVITY_FN.lock().unwrap().take()
}

/// Returns a function that sets the app's Application context, which must be a JNI global ref.
///
/// This returns `Some` only once, so only the internal Makepad framework can set it.
#[doc(hidden)]
pub fn get_application_context_setter_fn() -> Option<unsafe fn(jni_sys::jobject)> {
    SET_APPLICATION_CONTEXT_FN.lock().unwrap().take()
}

/// Sets the JavaVM: a standalone app's JNI_OnLoad (makepad-platform's `app_main!`), or the
/// makepad run host for a packed app (it calls this symbol).
#[no_mangle]
#[doc(hidden)]
pub extern "C" fn jni_on_load(vm: *mut std::ffi::c_void) {
    unsafe {
        VM = vm as _;
    }
}

/// Returns a raw pointer to the JavaVM instance initialized by the JNI layer.
///
/// If the JavaVM instance has not been initialized, this returns a null pointer.
#[inline(always)]
pub fn get_java_vm() -> *mut jni_sys::JavaVM {
    // SAFETY: just returning a raw pointer.
    unsafe { VM }
}

/// Returns a raw pointer to the main Makepad Activity instance.
///
/// Note that the caller should not cache or re-use the returned activity pointer,
/// but should instead re-call this function whenever the activity instance is needed.
/// This is because the activity instance may be destroyed and recreated behind the scenes
/// upon certain system actions, e.g., when the device is rotated,
/// the app is put into split screen, resized/moved, etc.
///
/// If the Activity instance has not been initialized, this returns a null pointer.
#[inline(always)]
pub fn get_activity() -> jni_sys::jobject {
    ACTIVITY.load(Ordering::Acquire)
}

/// Returns the app's Application context as a JNI global ref, or null before the first of
/// Makepad's components started. It exists even in a process with no Activity.
#[inline(always)]
pub fn get_application_context() -> jni_sys::jobject {
    APPLICATION_CONTEXT.load(Ordering::Acquire)
}

/// The `BroadcastReceiver` that hands each broadcast to the handler registered for its action.
pub const INTENT_RECEIVER_CLASS: &str = "dev.makepad.android.MakepadReceiver";
/// The invisible `Activity` that hands its intent to the handler registered for its action,
/// then finishes, revealing the activity below it.
pub const INTENT_ACTIVITY_CLASS: &str = "dev.makepad.android.MakepadIntentActivity";
/// The `JobService` that hands each job to the handler registered for its job id.
pub const JOB_SERVICE_CLASS: &str = "dev.makepad.android.MakepadJobService";

/// An intent one of Makepad's components got; `env` and `intent` are only valid during the call.
pub struct RawIntent {
    pub env: *mut jni_sys::JNIEnv,
    pub intent: jni_sys::jobject,
    /// Receiver deliveries: holds the process while it lives.
    pub keep_alive: Option<Box<dyn KeepAliveHandle>>,
}

/// Keeps the process running while it's held, so the work an intent started can finish.
pub trait KeepAliveHandle: Send + Sync + 'static {
    /// Runs `f` once if the OS takes the process's running time back before the handle drops:
    /// on the main thread, or right away if that already happened.
    fn on_expiring(&self, f: Box<dyn FnOnce() + Send>);
}

/// A handler for the intents with one action.
pub type IntentHandler = Arc<dyn Fn(RawIntent) + Send + Sync>;

/// Routes intents with this action to `handler`, called on the main thread; keep it quick.
/// Register it at process start (`AppMain::init_process`), since unhandled intents are dropped.
/// Returns false, keeping the first one, if the action already has a handler.
pub fn register_intent_handler(
    action: &'static str,
    handler: impl Fn(RawIntent) + Send + Sync + 'static,
) -> bool {
    register(&INTENT_HANDLERS, action, Arc::new(handler))
}

/// Returns the handler registered for this action, if any.
#[doc(hidden)]
pub fn get_intent_handler(action: &str) -> Option<IntentHandler> {
    get(&INTENT_HANDLERS, action)
}

/// A job Makepad's job service started, for the handler registered for its id.
pub struct RawJob {
    pub handle: Box<dyn JobHandle>,
}

/// A running job; dropping it without calling `finish` asks Android for another run.
pub trait JobHandle: Send + Sync + 'static {
    /// Runs `f` once if Android stops the job before it's finished (a time limit or a lost
    /// constraint): on the main thread, or right away if that already happened.
    fn on_stopping(&self, f: Box<dyn FnOnce() + Send>);
    /// Tells Android the job is done, `retry` asking for another run.
    /// If Android stopped it first, it runs again anyway, so `retry` changes nothing.
    fn finish(self: Box<Self>, retry: bool);
}

/// A handler for the jobs with one job id.
pub type JobHandler = Arc<dyn Fn(RawJob) + Send + Sync>;

/// Routes jobs with this id to `handler`, called on the main thread; false if the id is taken.
/// Register it at process start (`AppMain::init_process`), since unhandled jobs are dropped.
pub fn register_job_handler(job_id: i32, handler: impl Fn(RawJob) + Send + Sync + 'static) -> bool {
    register(&JOB_HANDLERS, job_id, Arc::new(handler))
}

/// Returns the handler registered for this job id, if any.
#[doc(hidden)]
pub fn get_job_handler(job_id: i32) -> Option<JobHandler> {
    get(&JOB_HANDLERS, job_id)
}

fn register<K: PartialEq, H>(handlers: &Mutex<Vec<(K, H)>>, key: K, handler: H) -> bool {
    let mut handlers = handlers.lock().unwrap_or_else(PoisonError::into_inner);
    if handlers.iter().any(|(registered, _)| *registered == key) {
        return false;
    }
    handlers.push((key, handler));
    true
}

fn get<K: PartialEq<Q>, Q, H: Clone>(handlers: &Mutex<Vec<(K, H)>>, key: Q) -> Option<H> {
    let handlers = handlers.lock().unwrap_or_else(PoisonError::into_inner);
    handlers
        .iter()
        .find(|(registered, _)| *registered == key)
        .map(|(_, handler)| handler.clone())
}
