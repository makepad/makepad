use super::{containment, walk_fp_bounded, Containment::*};

#[test]
fn only_jit_faultsafe_and_leaf_faults_are_contained() {
    // (jit, at_leave, unit, ctx, chained, safe, leaf)
    assert_eq!(containment(true, false, true, true, false, false, false, || false), Contain);
    assert_eq!(containment(false, false, true, true, false, true, false, || false), Contain);
    assert_eq!(containment(false, false, true, true, false, false, false, || true), Contain);
    // Rust/C host code with a recovery point: the process ends, never a longjmp past it
    assert_eq!(containment(false, false, true, true, false, false, false, || false), Die);
    // a library's own handler sees faults in its code first
    assert_eq!(containment(false, false, true, true, true, false, false, || true), PassOn);
    assert_eq!(containment(true, false, true, true, true, false, false, || false), Contain);
    // JIT code without a recovery point, or at the recovery entry: fatal report
    assert_eq!(containment(true, false, true, false, false, false, false, || false), FatalReport);
    assert_eq!(containment(false, true, true, true, false, false, false, || true), FatalReport);
    // no unit / no recovery point outside JIT code: not ours
    assert_eq!(containment(false, false, false, false, false, false, false, || true), PassOn);
    assert_eq!(containment(false, false, true, false, false, false, false, || true), PassOn);
    // an access into retired memory: never contained, from any code
    assert_eq!(containment(true, false, true, true, false, false, true, || false), Stale);
    assert_eq!(containment(false, false, true, true, false, true, true, || true), Stale);
    assert_eq!(containment(false, false, true, true, true, false, true, || false), Stale);
}

#[test]
fn frame_walk_stays_inside_the_stack() {
    super::ensure_altstack();
    // a chain of three records on this stack; the third points far outside it
    let mut recs = [[0u64; 2]; 3];
    let base = recs.as_ptr() as u64;
    recs[0] = [base + 16, 0x1111];
    recs[1] = [base + 32, 0x2222];
    recs[2] = [0x10, 0x3333];
    let mut out = [0u64; 8];
    let n = walk_fp_bounded(base, base, &mut out);
    assert_eq!(&out[..n], &[0x1111, 0x2222, 0x3333]);
    // a frame pointer below the walk's floor, misaligned, or above the stack: nothing read
    assert_eq!(walk_fp_bounded(base + 3, base, &mut out), 0);
    assert_eq!(walk_fp_bounded(base, base + 64, &mut out), 0);
    assert_eq!(walk_fp_bounded(u64::MAX - 15, base, &mut out), 0);
    // a chain that does not rise ends the walk
    recs[1] = [base, 0x2222];
    std::hint::black_box(&recs);
    assert_eq!(walk_fp_bounded(base, base, &mut out), 2);
}
