/// A build's silent scope is its own thread's: another thread's panic during it is not
/// silenced (the old per-build hook swap silenced every thread) and records its own position.
#[test]
fn ice_scope_is_per_thread_and_the_hook_is_never_swapped() {
    super::install_ice_hook();
    let s = super::IceScope::enter();
    crate::lifeline::clear_panic_at();
    let entered = super::ICE_SCOPE.with(|c| c.get()) > 0;
    let other = std::thread::spawn(|| {
        let in_scope = super::ICE_SCOPE.with(|c| c.get()) > 0;
        let r = std::panic::catch_unwind(|| panic!("ice-scope test panic"));
        (in_scope, r.is_err(), crate::lifeline::panic_at())
    })
    .join()
    .unwrap();
    // the build thread's own record is untouched by the other thread's panic
    let own = crate::lifeline::panic_at();
    // out of the silent scope before asserting: a failed assert here must print
    drop(s);
    assert!(entered);
    assert!(!other.0, "another thread inherited the build's silent scope");
    assert!(other.1);
    // the position as the panic reports it (file!(): workspace-relative under cargo), its tail
    // when longer than the record
    assert!(other.2.rsplit_once(':').is_some_and(|(f, _)| !f.is_empty() && file!().ends_with(f)), "the hook recorded no position in this file: {:?}", other.2);
    assert_eq!(own, "");
}
