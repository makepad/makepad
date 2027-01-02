use super::*;

/// A retired unit's entries leave every unit-keyed table and another unit's stay (a unit
/// allocated at a build script's address took its entries: an index out of bounds).
#[test]
fn a_retired_units_slots_leave_the_build_state_and_anothers_stay() {
    isolated_test!(a_retired_units_slots_leave_the_build_state_and_anothers_stay);
    let (gone, kept) = (usize::MAX - 64, usize::MAX - 128);
    UNVERIFIED_IN.lock().unwrap().extend([(gone, 1, 2), (kept, 3, 4)]);
    TWIN_USERS.lock().unwrap().extend([((gone, 5), vec![6]), ((kept, 11), vec![])]);
    BASE.lock().unwrap().twins.extend([(gone, 18, false), (kept, 19, true)]);
    assert_eq!(forget_unit_slots(gone), 3, "each table's entry of the retired unit");
    let mine = |k: usize| k == gone || k == kept;
    assert!(UNVERIFIED_IN.lock().unwrap().iter().filter(|e| mine(e.0)).copied().eq([(kept, 3, 4)]), "unverified");
    assert!(TWIN_USERS.lock().unwrap().keys().filter(|k| mine(k.0)).copied().eq([(kept, 11)]), "twin users");
    assert!(BASE.lock().unwrap().twins.iter().filter(|e| mine(e.0)).copied().eq([(kept, 19, true)]), "twin links held for the release");
}
