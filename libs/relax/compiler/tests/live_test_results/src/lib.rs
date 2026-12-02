use std::panic::PanicHookInfo;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Once, OnceLock};

pub fn value() -> u32 { 1 }

/// What `fresh_statics` added in this run: a rerun after an edit starts it at 0, as a fresh run does.
static ADDED: AtomicU32 = AtomicU32::new(0);

#[test]
fn value_is_one() { assert_eq!(value(), 1); }

#[test]
fn fresh_statics() { assert_eq!(ADDED.fetch_add(value(), Ordering::SeqCst), 0); }

/// A panic hook installed once in front of the one there was, as a test helper chains its own. A
/// rerun starts std's hook as a fresh process has it, with the program's statics: the hook installed
/// again finds std's default in front of it, not the earlier run's hook (itself: a panic called it
/// forever, and the test never finished).
static INSTALL: Once = Once::new();
static PREVIOUS: OnceLock<Box<dyn Fn(&PanicHookInfo<'_>) + Sync + Send>> = OnceLock::new();

#[test]
fn chained_hook() {
    INSTALL.call_once(|| {
        let _ = PREVIOUS.set(std::panic::take_hook());
        std::panic::set_hook(Box::new(|info| if let Some(previous) = PREVIOUS.get() { previous(info) }));
    });
    // (it reaches value(), so an edit of value() reruns it)
    let reached = value();
    assert!(std::panic::catch_unwind(move || panic!("chained_hook's panic, value {reached}")).is_err());
}

/// A data file an item reads (a fixture's text): its edit reaches the tests through this item.
const NOTE: &str = include_str!("note.txt");

#[test]
fn independent() { assert_eq!(2 + 2, 4); assert!(!NOTE.is_empty()); }

#[test]
#[ignore]
fn ignored() { panic!("ignored"); }

#[test]
fn filtered() { panic!("filtered"); }
