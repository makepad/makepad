#![forbid(unsafe_code)]
use makepad_web_wasm::{compile, Invocation, Step, Val, WasmLimits, WasmStore};
use std::sync::Arc;
use makepad_web_wasm::jit::WasmJitBackend;

const I32: u8 = 0x7f;
const V128: u8 = 0x7b;

fn length_prefixed(out: &mut Vec<u8>, bytes: &[u8]) {
    let mut size = bytes.len();
    while size >= 128 {
        out.push(size as u8 | 0x80);
        size >>= 7;
    }
    out.push(size as u8);
    out.extend_from_slice(bytes);
}

// Each module defines one (i32) -> result kernel and one page of linear memory.
fn kernel(result: u8, body: &[u8], jit: Option<Arc<dyn WasmJitBackend>>) -> WasmStore {
    let mut bytes = b"\0asm\x01\0\0\0".to_vec();
    let mut code = vec![1];
    length_prefixed(&mut code, body);
    for (id, payload) in [(1, &[1, 0x60, 1, I32, 1, result][..]), (3, &[1, 0]),
                          (5, &[1, 0, 1]), (10, code.as_slice())] {
        bytes.push(id);
        length_prefixed(&mut bytes, payload);
    }
    let module = compile(&bytes, WasmLimits::default()).unwrap();
    let mut store = WasmStore::default();
    store.set_jit_backend(jit);
    store.instantiate(Arc::new(module), &[]).unwrap();
    store
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kernel { Fib, Sieve, Matrix, Dot }
pub const KERNELS: [(Kernel, &str, u32); 4] = [
    (Kernel::Fib, "fib(18)", 3), (Kernel::Sieve, "sieve(2048)", 3),
    (Kernel::Matrix, "matmul(16x16)", 2), (Kernel::Dot, "simd_dot(1024)", 40),
];

fn matrix_cell(i: i32, j: i32) -> i32 { (0..16).map(|k| (i-k) * (2*k+j)).sum() }

pub fn setup(which: Kernel, jit: Option<Arc<dyn WasmJitBackend>>) -> (WasmStore, i32, Val) {
    match which {
        Kernel::Fib => {
            // fib(n) = n for n < 2, else fib(n-1) + fib(n-2).
            let fib = [0, 0x20,0, 0x41,2, 0x48, 4,I32, 0x20,0, 5,
                0x20,0, 0x41,1, 0x6b, 0x10,0, 0x20,0, 0x41,2, 0x6b, 0x10,0, 0x6a, 11, 11];
            (kernel(I32, &fib, jit), 18, Val::I32(2584))
        }
        Kernel::Sieve => {
            // For each unmarked p in [2,n), count p and mark p*p, p*p+p, ...
            let sieve = [1,3,I32, 0x41,0, 0x41,0, 0x20,0, 0xfc,11,0, // clear n bytes
                0x41,2, 0x21,1, 3,0x40,                             // p = 2
                0x20,1, 0x2d,0,0, 0x45, 4,0x40,                    // if !marked[p]
                0x20,3, 0x41,1, 0x6a, 0x21,3,                      // count++
                0x20,1, 0x20,1, 0x6c, 0x21,2, 2,0x40, 3,0x40,      // j = p*p
                0x20,2, 0x20,0, 0x4e, 13,1,                        // break if j >= n
                0x20,2, 0x41,1, 0x3a,0,0,                          // marked[j] = 1
                0x20,2, 0x20,1, 0x6a, 0x21,2, 12,0, 11, 11, 11,    // j += p
                0x20,1, 0x41,1, 0x6a, 0x22,1, 0x20,0, 0x48, 13,0, 11, 0x20,3, 11];
            (kernel(I32, &sieve, jit), 2048, Val::I32(309))
        }
        Kernel::Matrix => {
            // C[i,j] = sum_k A[i,k] * B[k,j], with one row-major matrix at each offset.
            let mut matrix = vec![1,4,I32, 3,0x40, 0x41,0, 0x21,2, 3,0x40, // i, j loops
                0x41,0, 0x21,3, 0x41,0, 0x21,4, 3,0x40, 0x20,4];             // k, sum = 0
            let index = |row, col| [0x20,row, 0x20,0, 0x6c, 0x20,col, 0x6a, 0x41,2, 0x74];
            let next = |var| [0x20,var, 0x41,1, 0x6a, 0x22,var, 0x20,0, 0x48, 13,0, 11];
            matrix.extend(index(1,3));
            matrix.extend([0x28,2,0]);
            matrix.extend(index(3,2));
            matrix.extend([0x28,2,0x80,8, 0x6c, 0x6a, 0x21,4]); // B offset = 1024
            matrix.extend(next(3));
            matrix.extend(index(1,2));
            matrix.extend([0x20,4, 0x36,2,0x80,16]);             // C offset = 2048
            matrix.extend(next(2));
            matrix.extend(next(1));
            matrix.extend([0x41,0, 0x28,2,0x80,16, 11]);
            let mut store = kernel(I32, &matrix, jit);
            let a = |i: i32, k: i32| i - k;
            let b = |k: i32, j: i32| 2*k + j;
            for i in 0..16 {
                for j in 0..16 {
                    let at = 4*(16*i+j) as usize;
                    let mem = &mut store.memories[0].bytes;
                    mem[at..at+4].copy_from_slice(&a(i,j).to_le_bytes());
                    mem[1024+at..1028+at].copy_from_slice(&b(i,j).to_le_bytes());
                }
            }
            (store, 16, Val::I32(matrix_cell(0,0)))
        }
        Kernel::Dot => {
            // Accumulate i32x4.dot_i16x8_s over 128 pairs of vectors 2048 bytes apart.
            let dot = [2,1,I32,1,V128, 3,0x40, 0x20,2, 0x20,1, 0xfd,0,4,0,
                0x20,1, 0xfd,0,4,0x80,16, 0xfd,0xba,1, 0xfd,0xae,1, 0x21,2,
                0x20,1, 0x41,16, 0x6a, 0x22,1, 0x20,0, 0x48, 13,0, 11, 0x20,2, 11];
            let mut store = kernel(V128, &dot, jit);
            let mut sums = [0i32; 4];
            for i in 0..1024 {
                let (x, y) = ((i % 19) as i16 - 9, (i % 31) as i16 - 15);
                let mem = &mut store.memories[0].bytes;
                mem[2*i..2*i+2].copy_from_slice(&x.to_le_bytes());
                mem[2048+2*i..2050+2*i].copy_from_slice(&y.to_le_bytes());
                sums[i % 8 / 2] += i32::from(x) * i32::from(y);
            }
            let lanes = std::array::from_fn(|i| sums[i/4].to_le_bytes()[i%4]);
            (store, 2048, Val::V128(lanes))
        }
    }
}

pub fn verify_memory(which: Kernel, store: &WasmStore) {
    if which != Kernel::Matrix { return; }
    for i in 0..16 {
        for j in 0..16 {
            let at = 2048 + 4*(16*i+j) as usize;
            assert_eq!(store.memories[0].bytes[at..at+4], matrix_cell(i,j).to_le_bytes());
        }
    }
}

pub fn run(store: &mut WasmStore, input: i32) -> Val {
    let addr = store.instances[0].funcs[0];
    let mut call = Invocation::new(store, addr, &[Val::I32(input)]).unwrap();
    let Step::Done(results) = call.run(store, &mut 1_000_000, |_| true).unwrap() else { panic!("unexpected import"); };
    results[0]
}
