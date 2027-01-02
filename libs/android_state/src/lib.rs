//! The crate responsible for holding Makepad's Android-specific context states.
//!
//! These states are:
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
//! 3. The application `Context`, set once when the process starts, whether
//!    an Activity or a background component (a broadcast receiver, a job) started it.
//!    Unlike the Activity, it exists in a process that never shows a window.
//!
//! The crate also holds the handlers that background components run: an app registers
//! a handler for an intent action ([`register_intent_handler`]) or a job id
//! ([`register_job_handler`]) before Android delivers one (from `AppMain::init_process`).
//!
//! ## Usage
//! You probably want to use the [`robius-android-env`] crate instead of
//! using this crate directly.
//!
//! External users of this crate should mostly care about these functions:
//! 1. [`get_java_vm()`]: returns a pointer to the JavaVM instance,
//!    through which you can obtain the JNI environment.
//! 2. [`get_activity()`]: returns a pointer to the current Makepad Activity instance.
//! 3. [`get_application_context()`]: returns a pointer to the application Context.
//! 4. [`register_intent_handler()`] and [`register_job_handler()`].
//!
//! The other functions are intended for Makepad-internal use only,
//! and will not be useful for external users.
//!
//! [`robius-android-env`]: https://github.com/project-robius/robius-android-env

use makepad_jni_sys as jni_sys;
use std::sync::{
    atomic::{AtomicPtr, Ordering},
    Arc, Mutex, MutexGuard, PoisonError,
};

static ACTIVITY: AtomicPtr<jni_sys::_jobject> = AtomicPtr::new(std::ptr::null_mut());
static APPLICATION_CONTEXT: AtomicPtr<jni_sys::_jobject> = AtomicPtr::new(std::ptr::null_mut());
static VM: AtomicPtr<jni_sys::JavaVM> = AtomicPtr::new(std::ptr::null_mut());

static SET_ACTIVITY_FN: Mutex<Option<unsafe fn(jni_sys::jobject)>> = {
    unsafe fn set_activity(activity: jni_sys::jobject) {
        ACTIVITY.store(activity, Ordering::Release);
    }

    std::sync::Mutex::new(Some(set_activity))
};

static SET_APPLICATION_CONTEXT_FN: Mutex<Option<unsafe fn(jni_sys::jobject)>> = {
    /// # Safety
    /// `context` is a global reference to the application `Context` that is never deleted:
    /// [`get_application_context`] hands it out for the rest of the process.
    unsafe fn set_application_context(context: jni_sys::jobject) {
        APPLICATION_CONTEXT.store(context, Ordering::Release);
    }

    std::sync::Mutex::new(Some(set_application_context))
};

static INTENT_HANDLERS: Mutex<Vec<(String, IntentHandler)>> = Mutex::new(Vec::new());
static JOB_HANDLERS: Mutex<Vec<(i32, JobHandler)>> = Mutex::new(Vec::new());

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Returns a function that can be used to set the current Makepad Activity instance.
///
/// This will return `Some` only once, which guarantees that only the
/// internal Makepad framework can obtain the function to set the activity instance.
#[doc(hidden)]
pub fn get_activity_setter_fn() -> Option<unsafe fn(jni_sys::jobject)> {
    lock(&SET_ACTIVITY_FN).take()
}

/// Returns a function that sets the application Context (a global reference it keeps).
///
/// This will return `Some` only once, so only the internal Makepad framework sets it.
#[doc(hidden)]
pub fn get_application_context_setter_fn() -> Option<unsafe fn(jni_sys::jobject)> {
    lock(&SET_APPLICATION_CONTEXT_FN).take()
}

/// Sets the JavaVM: a standalone app's JNI_OnLoad (makepad-platform's `app_main!`), or the
/// makepad run host for a packed app (it calls this symbol).
#[no_mangle]
#[doc(hidden)]
pub extern "C" fn jni_on_load(vm: *mut std::ffi::c_void) {
    VM.store(vm.cast(), Ordering::Release);
}

/// Returns a raw pointer to the JavaVM instance initialized by the JNI layer.
///
/// If the JavaVM instance has not been initialized, this returns a null pointer.
#[inline(always)]
pub fn get_java_vm() -> *mut jni_sys::JavaVM {
    VM.load(Ordering::Acquire)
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

/// Returns a raw pointer (a global reference) to the application `Context`.
///
/// It lives as long as the process, and exists before any Activity does when a background
/// component started the process. Null before the process start reached Makepad.
#[inline(always)]
pub fn get_application_context() -> jni_sys::jobject {
    APPLICATION_CONTEXT.load(Ordering::Acquire)
}

/// The receiver class an app declares in its manifest for the broadcasts it handles.
pub const INTENT_RECEIVER_CLASS: &str = "dev.makepad.android.MakepadReceiver";
/// The activity class an app declares for intents that must start an activity (a notification
/// tap): it runs the handler and finishes without showing anything.
pub const INTENT_ACTIVITY_CLASS: &str = "dev.makepad.android.MakepadIntentActivity";
/// The `JobService` class an app declares for the jobs it schedules.
pub const JOB_SERVICE_CLASS: &str = "dev.makepad.android.MakepadJobService";

/// An intent delivered to its action's handler, on the main thread.
///
/// `env` and `intent` are valid only during the handler call: the handler reads what it needs
/// from the intent before it returns.
///
/// Nothing here tells who sent the intent. One forwarded from the main activity, or from another
/// exported component, can come from any app: its data and extras are untrusted input.
pub struct RawIntent {
    /// The JNI environment of the calling thread.
    pub env: *mut jni_sys::JNIEnv,
    /// A local reference to the `android.content.Intent`.
    pub intent: jni_sys::jobject,
    /// For a broadcast: holding it keeps the process alive for the work the intent started,
    /// dropping it says the work is done. `None` when an Activity delivered the intent.
    pub keep_alive: Option<Box<dyn KeepAliveHandle>>,
}

/// Keeps the process alive for a broadcast's work while it is held.
pub trait KeepAliveHandle: Send + Sync + 'static {
    /// Runs `f` once, when Android stops keeping the process alive for this work (at once if it
    /// already did): the work should wrap up, as the process may be killed soon after.
    fn on_expiring(&self, f: Box<dyn FnOnce() + Send>);
}

/// Handles the intents of one action.
pub type IntentHandler = Arc<dyn Fn(RawIntent) + Send + Sync>;

/// Registers `handler` for intents whose action is `action`. Returns `false`, keeping the
/// first handler, when the action already has one.
///
/// The one handler gets the action's intents from every source:
/// - a broadcast ([`INTENT_RECEIVER_CLASS`]);
/// - an intent that must start an activity ([`INTENT_ACTIVITY_CLASS`]);
/// - an intent that starts the main activity or reaches the running one, when one of the
///   `<intent-filter>`s the manifest gives that activity accepts it (never `ACTION_MAIN`).
///
/// The main activity is exported, so any app can send the last kind: treat such an intent, its
/// data and its extras as untrusted input. Give the app's private intents actions of their own,
/// which no filter of the main activity declares.
///
/// The main activity's `ACTION_VIEW` and `ACTION_SEND` intents still arrive as `Event::AppOpen`
/// too: an app that registers a handler for one of them acts on only one of the two.
pub fn register_intent_handler(action: &str, handler: impl Fn(RawIntent) + Send + Sync + 'static) -> bool {
    register(&INTENT_HANDLERS, action.to_string(), Arc::new(handler))
}

/// The handler registered for `action`.
#[doc(hidden)]
pub fn get_intent_handler(action: &str) -> Option<IntentHandler> {
    get(&INTENT_HANDLERS, |registered| registered == action)
}

/// A started job, delivered to its job id's handler on the main thread.
pub struct RawJob {
    /// The id the job was scheduled with (`JobInfo.Builder`).
    pub job_id: i32,
    /// The running job: the handler (or the work it started) finishes it.
    pub handle: Box<dyn JobHandle>,
}

/// A running job.
///
/// Dropping it without [`finish`](JobHandle::finish) reports the job unfinished, and Android
/// schedules it again (as `finish(true)`).
pub trait JobHandle: Send + Sync + 'static {
    /// Runs `f` once, when Android stops the job before it finished (at once if it already did):
    /// the work should stop, Android schedules the job again.
    fn on_stopping(&self, f: Box<dyn FnOnce() + Send>);
    /// The job's work is done; `retry` asks Android to schedule it again.
    fn finish(self: Box<Self>, retry: bool);
}

/// Handles the jobs of one job id.
pub type JobHandler = Arc<dyn Fn(RawJob) + Send + Sync>;

/// Registers `handler` for jobs scheduled with `job_id`. Returns `false`, keeping the first
/// handler, when the id already has one.
pub fn register_job_handler(job_id: i32, handler: impl Fn(RawJob) + Send + Sync + 'static) -> bool {
    register(&JOB_HANDLERS, job_id, Arc::new(handler))
}

/// The handler registered for `job_id`.
#[doc(hidden)]
pub fn get_job_handler(job_id: i32) -> Option<JobHandler> {
    get(&JOB_HANDLERS, |registered| *registered == job_id)
}

fn register<K: PartialEq, H>(handlers: &Mutex<Vec<(K, H)>>, key: K, handler: H) -> bool {
    let mut handlers = lock(handlers);
    if handlers.iter().any(|(registered, _)| *registered == key) {
        return false;
    }
    handlers.push((key, handler));
    true
}

fn get<K, H: Clone>(handlers: &Mutex<Vec<(K, H)>>, is_key: impl Fn(&K) -> bool) -> Option<H> {
    lock(handlers).iter().find(|(registered, _)| is_key(registered)).map(|(_, handler)| handler.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn an_intent_action_keeps_its_first_handler() {
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        assert!(get_intent_handler("test.action.FIRST").is_none());
        assert!(register_intent_handler("test.action.FIRST", |_| {
            CALLS.fetch_add(1, Ordering::Relaxed);
        }));
        assert!(!register_intent_handler("test.action.FIRST", |_| {
            CALLS.fetch_add(100, Ordering::Relaxed);
        }));
        let handler = get_intent_handler("test.action.FIRST").expect("registered");
        handler(RawIntent { env: std::ptr::null_mut(), intent: std::ptr::null_mut(), keep_alive: None });
        assert_eq!(CALLS.load(Ordering::Relaxed), 1);
        assert!(get_intent_handler("test.action.OTHER").is_none());
    }

    #[test]
    fn a_job_id_keeps_its_first_handler() {
        struct Done(Arc<AtomicUsize>);
        impl JobHandle for Done {
            fn on_stopping(&self, _: Box<dyn FnOnce() + Send>) {}
            fn finish(self: Box<Self>, retry: bool) {
                self.0.store(if retry { 2 } else { 1 }, Ordering::Relaxed);
            }
        }
        assert!(register_job_handler(7001, |job| job.handle.finish(job.job_id != 7001)));
        assert!(!register_job_handler(7001, |job| job.handle.finish(true)));
        assert!(get_job_handler(7002).is_none());
        let finished = Arc::new(AtomicUsize::new(0));
        let handler = get_job_handler(7001).expect("registered");
        handler(RawJob { job_id: 7001, handle: Box::new(Done(finished.clone())) });
        assert_eq!(finished.load(Ordering::Relaxed), 1, "the first handler finished without retry");
    }

    #[test]
    fn the_context_setters_are_handed_out_once() {
        let set = get_application_context_setter_fn().expect("first take");
        assert!(get_application_context_setter_fn().is_none());
        let fake = std::ptr::NonNull::<jni_sys::_jobject>::dangling().as_ptr();
        // SAFETY: the setter only stores the pointer, and nothing here dereferences it
        unsafe { set(fake) };
        assert_eq!(get_application_context(), fake);
    }
}
