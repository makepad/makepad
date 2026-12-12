//! The Rust half of makepad's Android components: process start, and handing intents and jobs
//! to the handlers crates register in makepad-android-state.

use {
    crate::cx::Cx,
    makepad_android_state::{JobHandle, KeepAliveHandle, RawIntent, RawJob},
    makepad_jni_sys::{self as jni_sys, registration as reg},
    std::{
        ffi::{c_void, CStr},
        mem::ManuallyDrop,
        panic::{catch_unwind, AssertUnwindSafe},
        sync::{Arc, Mutex, MutexGuard, Once, OnceLock, PoisonError, Weak},
    },
};

// The same values as `MakepadBackground.SOURCE_RECEIVER` and `SOURCE_ACTIVITY`.
const SOURCE_RECEIVER: jni_sys::jint = 0;
const SOURCE_ACTIVITY: jni_sys::jint = 1;
const JNI_OK: jni_sys::jint = 0;

/// `MakepadBackground` and the two methods Rust calls on it.
struct BackgroundClass {
    class: jni_sys::jclass,
    release: jni_sys::jmethodID,
    finish_job: jni_sys::jmethodID,
}

// A global class ref and its method ids work on every thread.
unsafe impl Send for BackgroundClass {}
unsafe impl Sync for BackgroundClass {}

static BACKGROUND_CLASS: OnceLock<BackgroundClass> = OnceLock::new();

/// Every makepad component calls this first, on the main thread, before any app code runs.
///
/// # Safety
/// `env` and `app_context` must be the JNI env and Application context its JNI call got.
pub(crate) unsafe fn process_start(env: *mut jni_sys::JNIEnv, app_context: jni_sys::jobject) {
    static PROCESS_START: Once = Once::new();
    PROCESS_START.call_once(|| {
        Cx::init_log();
        if let Some(set_application_context) = makepad_android_state::get_application_context_setter_fn() {
            set_application_context(((**env).NewGlobalRef.unwrap())(env, app_context));
        }
        // `FindClass` on our own threads only sees system classes, so we look this one up now.
        // Each lookup only runs if the one before it didn't leave an exception pending.
        let class = ((**env).FindClass.unwrap())(env, c"dev/makepad/android/MakepadBackground".as_ptr());
        let get_static_method_id = (**env).GetStaticMethodID.unwrap();
        let release = if class.is_null() {
            std::ptr::null_mut()
        } else {
            get_static_method_id(env, class, c"release".as_ptr(), c"(J)V".as_ptr())
        };
        let finish_job = if release.is_null() {
            std::ptr::null_mut()
        } else {
            get_static_method_id(env, class, c"finishJob".as_ptr(), c"(JZ)V".as_ptr())
        };
        let global_class = if finish_job.is_null() {
            std::ptr::null_mut()
        } else {
            ((**env).NewGlobalRef.unwrap())(env, class)
        };
        clear_exception(env);
        if !class.is_null() {
            ((**env).DeleteLocalRef.unwrap())(env, class);
        }
        if global_class.is_null() {
            crate::error!("Couldn't find MakepadBackground, so Android keep-alives and jobs are never released");
        } else {
            let _ = BACKGROUND_CLASS.set(BackgroundClass {
                class: global_class,
                release,
                finish_job,
            });
        }
    });
    crate::app_main::run_init_process();
}

/// Registers the natives `MakepadBackground` and `MakepadIntentActivity` call, after the HAL's.
///
/// # Safety
/// `env` is this thread's JNI env, from the library's `JNI_OnLoad`.
pub(crate) unsafe fn register_natives(env: *mut jni_sys::JNIEnv) -> Result<(), String> {
    let class = ((**env).FindClass.unwrap())(env, c"dev/makepad/android/MakepadNative".as_ptr());
    if class.is_null() {
        clear_exception(env);
        return Err("no dev.makepad.android.MakepadNative class".into());
    }
    let natives: [(&str, &str, *mut c_void); 6] = [
        ("onIntent", "(Landroid/content/Intent;IJ)J", on_intent as *mut c_void),
        ("onWorkExpiring", "(J)V", on_work_expiring as *mut c_void),
        ("dropWork", "(J)V", drop_work as *mut c_void),
        ("onJobStart", "(IJ)J", on_job_start as *mut c_void),
        ("onJobStopping", "(J)Z", on_job_stopping as *mut c_void),
        ("dropJob", "(J)V", drop_job as *mut c_void),
    ];
    let result = reg::reflect(env, class).and_then(|reflected| {
        reg::register(env, class, &reflected, |name, sig| {
            let Some((_, expected, ptr)) = natives.iter().find(|(n, _, _)| *n == name) else { return Ok(None) };
            if sig != *expected {
                return Err(format!("MakepadNative.{name}: expected {expected}, reflected {sig}"));
            }
            Ok(Some(*ptr))
        })
    });
    clear_exception(env);
    ((**env).DeleteLocalRef.unwrap())(env, class);
    result.map(|_| ())
}

/// Runs `f` with this thread's JNI env, since a keep-alive or a job can be let go of on any
/// thread. A thread that isn't attached to the VM is attached just for the call.
fn with_background_class(f: impl FnOnce(*mut jni_sys::JNIEnv, &BackgroundClass)) {
    let Some(background_class) = BACKGROUND_CLASS.get() else {
        return;
    };
    unsafe {
        let vm = makepad_android_state::get_java_vm();
        let mut env: *mut jni_sys::JNIEnv = std::ptr::null_mut();
        let get_env = (**vm).GetEnv.unwrap();
        let was_attached = get_env(vm, (&mut env as *mut *mut jni_sys::JNIEnv).cast(), jni_sys::JNI_VERSION_1_6) == JNI_OK;
        if !was_attached && ((**vm).AttachCurrentThread.unwrap())(vm, &mut env, std::ptr::null_mut()) != JNI_OK {
            crate::error!("Couldn't attach a thread to the Java VM, so MakepadBackground missed a release");
            return;
        }
        // JNI calls aren't allowed while an exception is pending, so we set the caller's aside.
        let pending_exception = ((**env).ExceptionOccurred.unwrap())(env);
        if !pending_exception.is_null() {
            ((**env).ExceptionClear.unwrap())(env);
        }
        f(env, background_class);
        clear_exception(env);
        if !pending_exception.is_null() {
            ((**env).Throw.unwrap())(env, pending_exception);
            ((**env).DeleteLocalRef.unwrap())(env, pending_exception);
        }
        if !was_attached {
            ((**vm).DetachCurrentThread.unwrap())(vm);
        }
    }
}

/// Logs and clears a pending Java exception, so it can't break the next JNI call or reach Java.
unsafe fn clear_exception(env: *mut jni_sys::JNIEnv) {
    if ((**env).ExceptionCheck.unwrap())(env) != 0 {
        ((**env).ExceptionDescribe.unwrap())(env);
        ((**env).ExceptionClear.unwrap())(env);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs callbacks the OS triggered; a panicking one can't unwind into Java or skip the rest.
fn run_callbacks(callbacks: Vec<Box<dyn FnOnce() + Send>>, what: &str) {
    for callback in callbacks {
        if catch_unwind(AssertUnwindSafe(callback)).is_err() {
            crate::error!("An Android {what} callback panicked");
        }
    }
}

/// The callbacks for something the OS does at most once, like taking the running time back.
#[derive(Default)]
struct OsCallbacks {
    has_fired: bool,
    callbacks: Vec<Box<dyn FnOnce() + Send>>,
}

impl OsCallbacks {
    /// Keeps `f` for when the OS fires, or hands it back to run once unlocked if it already did.
    fn add(&mut self, f: Box<dyn FnOnce() + Send>) -> Option<Box<dyn FnOnce() + Send>> {
        if self.has_fired {
            return Some(f);
        }
        self.callbacks.push(f);
        None
    }

    /// The OS fired, so we hand back the callbacks for the caller to run once unlocked.
    fn take_on_fire(&mut self) -> Vec<Box<dyn FnOnce() + Send>> {
        self.has_fired = true;
        std::mem::take(&mut self.callbacks)
    }
}

/// The work a broadcast started; Java holds the process for it until the last keep-alive drops.
struct Work {
    id: jni_sys::jlong,
    expiring: Mutex<OsCallbacks>,
}

impl Drop for Work {
    fn drop(&mut self) {
        let id = self.id;
        with_background_class(|env, background_class| unsafe {
            ((**env).CallStaticVoidMethod.unwrap())(env, background_class.class, background_class.release, id);
        });
    }
}

struct KeepAlive(Arc<Work>);

impl KeepAliveHandle for KeepAlive {
    fn on_expiring(&self, f: Box<dyn FnOnce() + Send>) {
        let late = lock(&self.0.expiring).add(f);
        if let Some(f) = late {
            f();
        }
    }
}

/// A started job's state, which Java holds until the job is finished and its record is gone.
struct JobInner {
    java_job_id: jni_sys::jlong,
    progress: Mutex<JobProgress>,
}

#[derive(Default)]
struct JobProgress {
    /// Once the holder finished the job: whether it asked for another run.
    finished_with_retry: Option<bool>,
    on_stopping: OsCallbacks,
}

impl JobInner {
    fn finish(&self, retry: bool) {
        let mut progress = lock(&self.progress);
        if progress.finished_with_retry.is_some() {
            return;
        }
        progress.finished_with_retry = Some(retry);
        drop(progress);
        let java_job_id = self.java_job_id;
        with_background_class(|env, background_class| unsafe {
            ((**env).CallStaticVoidMethod.unwrap())(
                env,
                background_class.class,
                background_class.finish_job,
                java_job_id,
                retry as jni_sys::jint,
            );
        });
    }
}

/// The handle a job's handler gets; dropping it unfinished asks Android for another run.
struct Job(Arc<JobInner>);

impl JobHandle for Job {
    fn on_stopping(&self, f: Box<dyn FnOnce() + Send>) {
        let late = lock(&self.0.progress).on_stopping.add(f);
        if let Some(f) = late {
            f();
        }
    }

    fn finish(self: Box<Self>, retry: bool) {
        self.0.finish(retry);
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.0.finish(true);
    }
}

/// Hands an intent to the handler registered for its action. For a broadcast, it returns a weak
/// handle to the work if the handler kept its keep-alive, else 0.
unsafe extern "system" fn on_intent(
    env: *mut jni_sys::JNIEnv,
    _: jni_sys::jclass,
    intent: jni_sys::jobject,
    source: jni_sys::jint,
    work_id: jni_sys::jlong,
) -> jni_sys::jlong {
    if intent.is_null() {
        return 0;
    }
    let class = ((**env).GetObjectClass.unwrap())(env, intent);
    let get_action = ((**env).GetMethodID.unwrap())(env, class, c"getAction".as_ptr(), c"()Ljava/lang/String;".as_ptr());
    ((**env).DeleteLocalRef.unwrap())(env, class);
    let java_action = if get_action.is_null() {
        std::ptr::null_mut()
    } else {
        ((**env).CallObjectMethod.unwrap())(env, intent, get_action)
    };
    clear_exception(env);
    if java_action.is_null() {
        return 0;
    }
    let chars = ((**env).GetStringUTFChars.unwrap())(env, java_action, std::ptr::null_mut());
    let action = (!chars.is_null()).then(|| CStr::from_ptr(chars).to_string_lossy().into_owned());
    if !chars.is_null() {
        ((**env).ReleaseStringUTFChars.unwrap())(env, java_action, chars);
    }
    clear_exception(env);
    ((**env).DeleteLocalRef.unwrap())(env, java_action);
    let Some(action) = action else {
        return 0;
    };
    let Some(handler) = makepad_android_state::get_intent_handler(&action) else {
        static UNHANDLED_ACTIONS: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let mut unhandled_actions = lock(&UNHANDLED_ACTIONS);
        if !unhandled_actions.contains(&action) {
            crate::error!("Nothing handles the Android intent action {action}, so its intents are dropped");
            unhandled_actions.push(action);
        }
        return 0;
    };
    let work = match source {
        SOURCE_RECEIVER => Some(Arc::new(Work { id: work_id, expiring: Mutex::default() })),
        SOURCE_ACTIVITY => None,
        _ => return 0,
    };
    let raw_intent = RawIntent {
        env,
        intent,
        keep_alive: work.clone().map(|work| Box::new(KeepAlive(work)) as Box<dyn KeepAliveHandle>),
    };
    let result = catch_unwind(AssertUnwindSafe(|| handler(raw_intent)));
    clear_exception(env);
    if result.is_err() {
        crate::error!("The handler for the Android intent action {action} panicked, so its intent was dropped");
        return 0;
    }
    match work {
        Some(work) if Arc::strong_count(&work) > 1 => Weak::into_raw(Arc::downgrade(&work)) as usize as jni_sys::jlong,
        _ => 0,
    }
}

/// The OS is taking the process's running time back from this work.
unsafe extern "system" fn on_work_expiring(env: *mut jni_sys::JNIEnv, _: jni_sys::jclass, rust_work: jni_sys::jlong) {
    // Java keeps its weak handle until `dropWork`, so we only borrow it here.
    let work = ManuallyDrop::new(Weak::from_raw(rust_work as usize as *const Work));
    let Some(work) = work.upgrade() else {
        return;
    };
    let callbacks = lock(&work.expiring).take_on_fire();
    run_callbacks(callbacks, "keep-alive expiry");
    clear_exception(env);
}

unsafe extern "system" fn drop_work(_: *mut jni_sys::JNIEnv, _: jni_sys::jclass, rust_work: jni_sys::jlong) {
    drop(Weak::from_raw(rust_work as usize as *const Work));
}

/// Hands a started job to the handler registered for its id. It returns 0 only if there's none,
/// since a job whose handle was dropped still finishes through Java.
unsafe extern "system" fn on_job_start(
    env: *mut jni_sys::JNIEnv,
    _: jni_sys::jclass,
    job_id: jni_sys::jint,
    java_job_id: jni_sys::jlong,
) -> jni_sys::jlong {
    let Some(handler) = makepad_android_state::get_job_handler(job_id) else {
        crate::error!("Nothing handles Android job {job_id}, so Android drops it");
        return 0;
    };
    let job = Arc::new(JobInner { java_job_id, progress: Mutex::default() });
    let raw_job = RawJob { handle: Box::new(Job(job.clone())) };
    if catch_unwind(AssertUnwindSafe(|| handler(raw_job))).is_err() {
        crate::error!("The handler for Android job {job_id} panicked");
    }
    clear_exception(env);
    Arc::into_raw(job) as usize as jni_sys::jlong
}

/// Android is stopping the job early. Returns whether Android should run it again.
unsafe extern "system" fn on_job_stopping(
    env: *mut jni_sys::JNIEnv,
    _: jni_sys::jclass,
    rust_job: jni_sys::jlong,
) -> jni_sys::jboolean {
    // Java keeps its handle until `dropJob`, so we only borrow it here.
    let job = ManuallyDrop::new(Arc::from_raw(rust_job as usize as *const JobInner));
    let callbacks = {
        let mut progress = lock(&job.progress);
        // A finish that's still on its way to Java already said whether to run it again.
        if let Some(retry) = progress.finished_with_retry {
            return retry as jni_sys::jboolean;
        }
        progress.on_stopping.take_on_fire()
    };
    run_callbacks(callbacks, "job stop");
    clear_exception(env);
    true as jni_sys::jboolean
}

unsafe extern "system" fn drop_job(_: *mut jni_sys::JNIEnv, _: jni_sys::jclass, rust_job: jni_sys::jlong) {
    drop(Arc::from_raw(rust_job as usize as *const JobInner));
}
