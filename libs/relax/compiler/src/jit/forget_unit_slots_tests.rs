use super::*;

/// A retired unit's entries leave every unit-keyed table and another unit's stay (a unit
/// allocated at a build script's address took its provisional slots: an index out of bounds).
#[test]
fn a_retired_units_slots_leave_the_build_state_and_anothers_stay() {
    isolated_test!(a_retired_units_slots_leave_the_build_state_and_anothers_stay);
    let (gone, kept) = (usize::MAX - 64, usize::MAX - 128);
    PROVISIONAL.lock().unwrap().extend([(gone, 2461, vec![1]), (kept, 7, vec![])]);
    O2_LATER.lock().unwrap().extend([(gone, 2665), (kept, 8)]);
    UNVERIFIED_IN.lock().unwrap().extend([(gone, 1, 2), (kept, 3, 4)]);
    TWIN_PENDING.lock().unwrap().extend([(gone, 12), (kept, 13)]);
    AOT_DEFERRED.lock().unwrap().extend([(gone, 14, 1), (kept, 15, 1)]);
    COMPLETING.lock().unwrap().get_or_insert_with(Default::default).extend([(gone, 3695), (kept, 9)]);
    LINKED_PROVISIONAL.lock().unwrap().get_or_insert_with(Default::default).extend([((gone, 54074), 2), ((kept, 10), 1)]);
    TWIN_USERS.lock().unwrap().extend([((gone, 5), vec![6]), ((kept, 11), vec![])]);
    BASE.lock().unwrap().hit.extend([(gone, 16), (kept, 17)]);
    BASE.lock().unwrap().twins.extend([(gone, 18, false), (kept, 19, true)]);
    assert_eq!(forget_unit_slots(gone), 10, "each table's entry of the retired unit");
    let mine = |k: usize| k == gone || k == kept;
    assert!(PROVISIONAL.lock().unwrap().iter().filter(|e| mine(e.0)).map(|e| (e.0, e.1)).eq([(kept, 7)]), "provisional slots");
    assert!(O2_LATER.lock().unwrap().iter().filter(|e| mine(e.0)).copied().eq([(kept, 8)]), "O2 later");
    assert!(UNVERIFIED_IN.lock().unwrap().iter().filter(|e| mine(e.0)).copied().eq([(kept, 3, 4)]), "unverified");
    assert!(TWIN_PENDING.lock().unwrap().iter().filter(|e| mine(e.0)).copied().eq([(kept, 13)]), "twin callers");
    assert!(AOT_DEFERRED.lock().unwrap().iter().filter(|e| mine(e.0)).copied().eq([(kept, 15, 1)]), "aot roots");
    assert!(COMPLETING.lock().unwrap().as_ref().unwrap().iter().filter(|e| mine(e.0)).copied().eq([(kept, 9)]), "completing");
    assert!(LINKED_PROVISIONAL.lock().unwrap().as_ref().unwrap().keys().filter(|k| mine(k.0)).copied().eq([(kept, 10)]), "linked provisional");
    assert!(TWIN_USERS.lock().unwrap().keys().filter(|k| mine(k.0)).copied().eq([(kept, 11)]), "twin users");
    assert!(BASE.lock().unwrap().hit.iter().filter(|e| mine(e.0)).copied().eq([(kept, 17)]), "baseline slots held for the release");
    assert!(BASE.lock().unwrap().twins.iter().filter(|e| mine(e.0)).copied().eq([(kept, 19, true)]), "twin links held for the release");
}
