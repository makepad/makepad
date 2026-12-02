//! Panic capture. The engine installs one process-wide panic hook, once. On a thread the engine
//! marked, the hook records where the panic happened and prints nothing; on every other thread it
//! calls the hook that was there before, so other tests in the same binary keep their output.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::panic::{self, AssertUnwindSafe, PanicHookInfo};
use std::sync::{Once, OnceLock};

use crate::Class;

type Hook = Box<dyn Fn(&PanicHookInfo<'_>) + Sync + Send + 'static>;

static INSTALL: Once = Once::new();
static PREVIOUS: OnceLock<Hook> = OnceLock::new();

thread_local! {
    static FUZZ_THREAD: Cell<bool> = const { Cell::new(false) };
    static LAST: RefCell<Option<Recorded>> = const { RefCell::new(None) };
}

struct Recorded {
    file: String,
    line: u32,
    message: String,
}

/// What one failing call left behind: its class, its signature (`panic:<file>:<line>`) and the
/// panic message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub class: Class,
    pub signature: String,
    pub message: String,
}

impl Failure {
    /// A panic at `file:line`. A message that starts with `attempt to` is an arithmetic check
    /// (overflow, division by zero), class `Overflow`; any other is class `Panic`.
    pub fn panic(file: &str, line: u32, message: String) -> Failure {
        let class = if message.starts_with("attempt to") { Class::Overflow } else { Class::Panic };
        Failure { class, signature: format!("panic:{file}:{line}"), message }
    }
}

/// Installs the engine's hook in front of the current one. Later calls do nothing.
pub fn install_hook() {
    INSTALL.call_once(|| {
        let previous = panic::take_hook();
        let _ = PREVIOUS.set(previous);
        panic::set_hook(Box::new(hook));
    });
}

/// Marks the calling thread as a fuzz thread: its panics are recorded, not printed.
pub(crate) fn mark_fuzz_thread() {
    FUZZ_THREAD.with(|flag| flag.set(true));
}

fn hook(info: &PanicHookInfo<'_>) {
    if FUZZ_THREAD.try_with(Cell::get).unwrap_or(false) {
        let (file, line) = info.location().map_or((String::from("unknown"), 0), |at| (at.file().to_string(), at.line()));
        let message = payload_text(info.payload());
        let _ = LAST.try_with(|last| *last.borrow_mut() = Some(Recorded { file, line, message }));
        return;
    }
    #[cfg(test)]
    seam::delegated(std::thread::current().id());
    if let Some(previous) = PREVIOUS.get() {
        previous(info);
    }
}

pub(crate) fn payload_text(payload: &(dyn Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        text.to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        String::from("a panic with a non-string payload")
    }
}

/// Runs `run(input)` and returns how it failed, or `None` when it returned. The panic is caught;
/// on a marked thread with the hook installed nothing is printed.
pub(crate) fn call(run: impl Fn(&[u8]), input: &[u8]) -> Option<Failure> {
    let _ = LAST.try_with(|last| last.borrow_mut().take());
    let payload = match panic::catch_unwind(AssertUnwindSafe(|| run(input))) {
        Ok(()) => return None,
        Err(payload) => payload,
    };
    let recorded = LAST.try_with(|last| last.borrow_mut().take()).ok().flatten();
    let failure = match recorded {
        Some(Recorded { file, line, message }) => Failure::panic(&file, line, message),
        // Another hook replaced ours: the panic printed, and its location is not known.
        None => Failure::panic("unknown", 0, payload_text(&*payload)),
    };
    // A payload whose drop panics must not take the fuzz thread down with it.
    let _ = panic::catch_unwind(AssertUnwindSafe(move || drop(payload)));
    Some(failure)
}

#[cfg(test)]
pub(crate) mod seam {
    //! Test-only: the threads whose panics the hook passed on to the previous hook.
    use std::sync::Mutex;
    use std::thread::ThreadId;

    static DELEGATED: Mutex<Vec<ThreadId>> = Mutex::new(Vec::new());

    pub(crate) fn delegated(id: ThreadId) {
        if let Ok(mut ids) = DELEGATED.lock() {
            ids.push(id);
        }
    }

    pub(crate) fn was_delegated(id: ThreadId) -> bool {
        DELEGATED.lock().map(|ids| ids.contains(&id)).unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hook_is_silent_only_on_fuzz_threads() {
        install_hook();
        let plain = std::thread::spawn(|| panic!("a panic on a plain thread"));
        let plain_id = plain.thread().id();
        assert!(plain.join().is_err(), "the plain thread panicked");

        let (fuzz_id, failure) = std::thread::spawn(|| {
            mark_fuzz_thread();
            (std::thread::current().id(), call(|_| panic!("a panic on a fuzz thread"), &[]))
        })
        .join()
        .expect("the fuzz thread caught its panic");

        assert!(seam::was_delegated(plain_id), "a panic on a plain thread reaches the previous hook");
        assert!(!seam::was_delegated(fuzz_id), "a panic on a fuzz thread does not reach the previous hook");
        let failure = failure.expect("the fuzz thread's panic was caught");
        assert_eq!(failure.class, Class::Panic);
        assert_eq!(failure.message, "a panic on a fuzz thread");
        assert!(failure.signature.starts_with("panic:") && failure.signature.contains("catch.rs:"), "the signature names the panic's line: {}", failure.signature);
    }
}
