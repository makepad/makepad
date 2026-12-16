// A diamond DAG of constants invoking a `const fn` loop: without deduplicating
// `ConstCert` entries across `take_in` and `cert_note_body`, a 30-level diamond
// multiplies entries by 2^30 and exhausts memory.

const fn mix(mut x: u64, rounds: u32) -> u64 {
    let mut i = 0;
    while i < rounds {
        x = (x ^ 0x55aa) + 3;
        i += 1;
    }
    x
}

const L0: u64 = mix(1, 32);
const L1: u64 = mix(L0, 4) + L0;
const L2: u64 = mix(L1, 4) + L1;
const L3: u64 = mix(L2, 4) + L2;
const L4: u64 = mix(L3, 4) + L3;
const L5: u64 = mix(L4, 4) + L4;
const L6: u64 = mix(L5, 4) + L5;
const L7: u64 = mix(L6, 4) + L6;
const L8: u64 = mix(L7, 4) + L7;
const L9: u64 = mix(L8, 4) + L8;
const L10: u64 = mix(L9, 4) + L9;
const L11: u64 = mix(L10, 4) + L10;
const L12: u64 = mix(L11, 4) + L11;
const L13: u64 = mix(L12, 4) + L12;
const L14: u64 = mix(L13, 4) + L13;
const L15: u64 = mix(L14, 4) + L14;
const L16: u64 = mix(L15, 4) + L15;
const L17: u64 = mix(L16, 4) + L16;
const L18: u64 = mix(L17, 4) + L17;
const L19: u64 = mix(L18, 4) + L18;
const L20: u64 = mix(L19, 4) + L19;
const L21: u64 = mix(L20, 4) + L20;
const L22: u64 = mix(L21, 4) + L21;
const L23: u64 = mix(L22, 4) + L22;
const L24: u64 = mix(L23, 4) + L23;
const L25: u64 = mix(L24, 4) + L24;
const L26: u64 = mix(L25, 4) + L25;
const L27: u64 = mix(L26, 4) + L26;
const L28: u64 = mix(L27, 4) + L27;
const L29: u64 = mix(L28, 4) + L28;
static TOP: u64 = L29 + L29;

#[test]
fn const_cert_diamond_dag_stays_bounded() {
    let mut expected = mix(1, 32);
    for _ in 1..=29 {
        expected = mix(expected, 4) + expected;
    }
    assert_eq!(TOP, expected + expected);
}
