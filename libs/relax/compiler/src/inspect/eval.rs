//! What an `eval` (relax-inspect) leaves in the runtime: the symbol its code reports through,
//! and whether this thread runs one.

thread_local! {
    /// (type, value) the eval fn reported (tags 0 and 1)
    static RESULT: std::cell::RefCell<(Option<String>, Option<String>)> = const { std::cell::RefCell::new((None, None)) };
    static IN_EVAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Is this thread running an `eval` (its panics are the eval's answer, never parked)?
pub fn in_eval() -> bool {
    IN_EVAL.try_with(|c| c.get()).unwrap_or(false)
}

/// std::relax::probe::__eval's answer: tag 0 the type, 1 the value.
pub extern "C" fn relax_probe_result(tag: u32, t: *const u8, n: usize) {
    let _kept = crate::zone_alloc::kept();
    let s = String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(t, n) }).into_owned();
    let _ = RESULT.try_with(|r| {
        let mut r = r.borrow_mut();
        if tag == 0 {
            r.0 = Some(s);
        } else {
            r.1 = Some(s);
        }
    });
}

/// Runs `f`, an eval fn's call, on this thread: its result, and the (type, value) it reported.
pub fn evaluating<R>(f: impl FnOnce() -> R) -> (R, (Option<String>, Option<String>)) {
    let _ = RESULT.try_with(|r| *r.borrow_mut() = (None, None));
    let _ = IN_EVAL.try_with(|c| c.set(true));
    let r = f();
    let _ = IN_EVAL.try_with(|c| c.set(false));
    (r, RESULT.try_with(|r| std::mem::take(&mut *r.borrow_mut())).unwrap_or_default())
}
