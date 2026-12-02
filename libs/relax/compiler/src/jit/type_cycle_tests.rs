use super::{TypeCycle, TyId};
use crate::conc::MemoMap;

fn walk(t: TyId, cycle: &mut TypeCycle, cache: &MemoMap<TyId, bool>, seed: bool, decisive: bool, visits: &mut [usize; 32]) -> bool {
    cycle.query(t, cache, seed, |cycle| {
        visits[t.0 as usize] += 1;
        if t.0 == 30 { return if decisive { !seed } else { seed }; }
        if t.0 == 31 { return seed; }
        let mut changed = false;
        for next in [(t.0 + 1) % 30, (t.0 + 2) % 30, 0] {
            changed |= walk(TyId(next), cycle, cache, seed, decisive, visits) != seed;
        }
        if t.0 == 0 {
            // The SCC is still provisional, including members whose calls returned.
            for i in 0..30 { assert_eq!(cache.get(&TyId(i)), None); }
            // An independent component below a cycle must keep its own answer.
            changed |= walk(TyId(31), cycle, cache, seed, decisive, visits) != seed;
            assert_eq!(cache.get(&TyId(31)), Some(seed));
            changed |= walk(TyId(30), cycle, cache, seed, decisive, visits) != seed;
        }
        if changed { !seed } else { seed }
    })
}

#[test]
fn recursive_types_are_computed_once_and_published_at_the_root() {
    for seed in [false, true] {
        for decisive in [false, true] {
            for root in [0, 15, 29] {
                let cache = MemoMap::with_bits(4);
                let mut visits = [0; 32];
                let answer = if decisive { !seed } else { seed };
                assert_eq!(walk(TyId(root), &mut TypeCycle::default(), &cache, seed, decisive, &mut visits), answer);
                for i in 0..31 {
                    assert_eq!(cache.get(&TyId(i)), Some(answer));
                    assert_eq!(walk(TyId(i), &mut TypeCycle::default(), &cache, seed, decisive, &mut visits), answer);
                }
                assert_eq!(cache.get(&TyId(31)), Some(seed));
                assert_eq!(visits, [1; 32]);
            }
        }
    }
}
