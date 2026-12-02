// Differential regression for passes.rs::specialize_state_self_loops (a loop's state that stays
// the same jumps straight back to its arm). Run with rustc -O --test --edition 2021, and Relax at
// O1 and RELAX_O3=1 RELAX_O3_CALLS=3 (RELAX_OPT=-selfstate: the pass off).
// A tokenizer with line and block comments, strings with escapes, identifiers, numbers and a
// default arm, on inputs that end in every state; and a machine whose next state is sometimes
// not a constant. Every transition and exit is hashed.

#[derive(Clone, Copy, PartialEq, Debug)]
enum St {
    Start,
    Ident,
    Num,
    Str,
    StrEsc,
    Slash,
    Line,
    Block,
    BlockStar,
    Punct,
}

fn mix(h: u64, v: u64) -> u64 {
    (h.rotate_left(5) ^ v).wrapping_mul(0x100_0000_01b3)
}

/// (the hash of every token, the state at the end of input)
#[inline(never)]
fn tokens(src: &[u8]) -> (u64, St) {
    let mut st = St::Start;
    let (mut h, mut ntok) = (0u64, 0u64);
    let mut start = 0usize;
    for (i, &c) in src.iter().enumerate() {
        let (next_st, emit) = match st {
            St::Start => match c {
                b'a'..=b'z' | b'A'..=b'Z' | b'_' => (St::Ident, false),
                b'0'..=b'9' => (St::Num, false),
                b'"' => (St::Str, false),
                b'/' => (St::Slash, false),
                b' ' | b'\n' | b'\t' | b'\r' => (St::Start, false),
                _ => (St::Punct, false),
            },
            St::Ident => match c {
                b'a'..=b'z' | b'A'..=b'Z' | b'_' | b'0'..=b'9' => (St::Ident, false),
                _ => (St::Start, true),
            },
            St::Num => match c {
                b'0'..=b'9' | b'.' => (St::Num, false),
                _ => (St::Start, true),
            },
            St::Str => match c {
                b'\\' => (St::StrEsc, false),
                b'"' => (St::Start, true),
                _ => (St::Str, false),
            },
            St::StrEsc => (St::Str, false),
            St::Slash => match c {
                b'/' => (St::Line, false),
                b'*' => (St::Block, false),
                _ => (St::Start, true),
            },
            St::Line => match c {
                b'\n' => (St::Start, true),
                _ => (St::Line, false),
            },
            St::Block => match c {
                b'*' => (St::BlockStar, false),
                _ => (St::Block, false),
            },
            St::BlockStar => match c {
                b'/' => (St::Start, true),
                b'*' => (St::BlockStar, false),
                _ => (St::Block, false),
            },
            St::Punct => (St::Start, true),
        };
        if emit {
            ntok += 1;
            h = mix(h, (st as u64) << 32 ^ (i - start) as u64 ^ (src[start] as u64) << 48);
            st = St::Start;
            start = i;
            let again = match c {
                b'a'..=b'z' | b'A'..=b'Z' | b'_' => St::Ident,
                b'0'..=b'9' => St::Num,
                b'"' => St::Str,
                b'/' => St::Slash,
                b' ' | b'\n' | b'\t' | b'\r' => St::Start,
                _ => St::Punct,
            };
            if next_st == St::Start || next_st == St::Punct {
                st = again;
            }
        } else {
            if st == St::Start && next_st != St::Start {
                start = i;
            }
            st = next_st;
        }
    }
    (mix(mix(h, ntok), start as u64), st)
}

/// Constant next states that loop, one computed from the byte (`7`, past every named arm, takes
/// the default arm), an early exit and a state read after the loop.
#[inline(never)]
fn machine(src: &[u8], mut st: u8) -> (u64, u8, usize) {
    let (mut h, mut i) = (0u64, 0usize);
    while i < src.len() {
        let c = src[i];
        i += 1;
        st = match st {
            0 => {
                if c == b'a' {
                    1
                } else {
                    h = h.wrapping_add(1);
                    0
                }
            }
            1 => {
                if c == b'*' {
                    c % 8
                } else {
                    h ^= i as u64;
                    1
                }
            }
            2 => {
                if c == b'\n' {
                    3
                } else if c == b'"' {
                    break;
                } else {
                    2
                }
            }
            3 => {
                h = mix(h, c as u64);
                if c < b'0' {
                    4
                } else {
                    3
                }
            }
            4 => 5,
            5 => {
                if c == b' ' {
                    0
                } else {
                    5
                }
            }
            _ => {
                if c == b'/' {
                    2
                } else {
                    h = mix(h, 99);
                    st
                }
            }
        };
    }
    (h, st, i)
}

#[test]
fn state_self_loops() {
    let alphabet = b"ab_Z09. \n\t\"\\/*+{}";
    let text = b"fn main() {\n    let x_1 = 42 + y * 3.5; // note\n    /* block ** comment */ s = \"str\\\"ing\\\\\";\n}\n";
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let mut ended = [0u32; 10];
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut src = Vec::new();
    // long enough for the O3 builds to install while the kernels are still being called
    for round in 0..400_000usize {
        src.clear();
        // runs of one byte keep a state looping; every length ends the input somewhere else
        while src.len() < round % 97 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let c = alphabet[seed as usize % alphabet.len()];
            let run = 1 + (seed >> 32) as usize % 6;
            src.extend(std::iter::repeat(c).take(run));
        }
        let (t, end) = tokens(&src);
        ended[end as usize] += 1;
        h = mix(mix(h, t), end as u64);
        for st in 0..8u8 {
            let (m, s, at) = machine(&src, st);
            h = mix(mix(mix(h, m), s as u64), at as u64);
        }
    }
    // every prefix of a source text: the input ends in each state of its path
    for n in 0..=text.len() {
        let (t, end) = tokens(&text[..n]);
        ended[end as usize] += 1;
        h = mix(mix(h, t), end as u64);
        let (m, s, at) = machine(&text[..n], (n % 8) as u8);
        h = mix(mix(mix(h, m), s as u64), at as u64);
    }
    // each state at the end of input
    for (s, tail) in [&b" "[..], b"ab", b"12", b"\"x", b"\"\\", b"/", b"//x", b"/*x", b"/**", b"+"].iter().enumerate() {
        let (t, end) = tokens(tail);
        assert_eq!(end as usize, s, "the input {:?} ends in state {}", tail, s);
        h = mix(mix(h, t), end as u64);
    }
    println!("| state_self_loops {:016x} {:?}", h, ended);
    // optimized rustc's result
    assert_eq!(h, 0xbe3e_d00d_6eaa_749f);
}
