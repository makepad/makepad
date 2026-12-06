//! Affine-quantized (4- and 8-bit, groups of 64) GEMV kernels compiled from
//! Splash into the CUDA primary context.
//!
//! Results agree bit for bit with the CUDA C++ kernels these replace, and
//! every entry point returns the same status for the same invalid or empty
//! arguments: an unsupported `bits` is 1 (`cudaErrorInvalidValue`), and a
//! launch the old kernels made with an empty grid is 9
//! (`cudaErrorInvalidConfiguration`).
use crate::splash_aux::{Constants, Kernels};
use crate::{cudaError_t, cudaStream_t};

pub const AFFINE_SPLASH_SOURCES: &[(&str, &str)] =
    &[("kernels/splash/affine.splash", include_str!("../kernels/splash/affine.splash"))];

static AFFINE: Kernels = Kernels::new("affine", AFFINE_SPLASH_SOURCES);

// [workgroup][bits][mode]
const QMV: [[[Constants; 3]; 2]; 3] = [
    [
        [
            &[("workgroup_size", 32), ("bits", 4), ("mode", 0)],
            &[("workgroup_size", 32), ("bits", 4), ("mode", 1)],
            &[("workgroup_size", 32), ("bits", 4), ("mode", 2)],
        ],
        [
            &[("workgroup_size", 32), ("bits", 8), ("mode", 0)],
            &[("workgroup_size", 32), ("bits", 8), ("mode", 1)],
            &[("workgroup_size", 32), ("bits", 8), ("mode", 2)],
        ],
    ],
    [
        [
            &[("workgroup_size", 64), ("bits", 4), ("mode", 0)],
            &[("workgroup_size", 64), ("bits", 4), ("mode", 1)],
            &[("workgroup_size", 64), ("bits", 4), ("mode", 2)],
        ],
        [
            &[("workgroup_size", 64), ("bits", 8), ("mode", 0)],
            &[("workgroup_size", 64), ("bits", 8), ("mode", 1)],
            &[("workgroup_size", 64), ("bits", 8), ("mode", 2)],
        ],
    ],
    [
        [
            &[("workgroup_size", 128), ("bits", 4), ("mode", 0)],
            &[("workgroup_size", 128), ("bits", 4), ("mode", 1)],
            &[("workgroup_size", 128), ("bits", 4), ("mode", 2)],
        ],
        [
            &[("workgroup_size", 128), ("bits", 8), ("mode", 0)],
            &[("workgroup_size", 128), ("bits", 8), ("mode", 1)],
            &[("workgroup_size", 128), ("bits", 8), ("mode", 2)],
        ],
    ],
];
// [workgroup][bits][rows]
const SELECT_PLANE: [[[Constants; 2]; 2]; 3] = [
    [
        [
            &[("workgroup_size", 32), ("bits", 4), ("rows", 0)],
            &[("workgroup_size", 32), ("bits", 4), ("rows", 1)],
        ],
        [
            &[("workgroup_size", 32), ("bits", 8), ("rows", 0)],
            &[("workgroup_size", 32), ("bits", 8), ("rows", 1)],
        ],
    ],
    [
        [
            &[("workgroup_size", 64), ("bits", 4), ("rows", 0)],
            &[("workgroup_size", 64), ("bits", 4), ("rows", 1)],
        ],
        [
            &[("workgroup_size", 64), ("bits", 8), ("rows", 0)],
            &[("workgroup_size", 64), ("bits", 8), ("rows", 1)],
        ],
    ],
    [
        [
            &[("workgroup_size", 128), ("bits", 4), ("rows", 0)],
            &[("workgroup_size", 128), ("bits", 4), ("rows", 1)],
        ],
        [
            &[("workgroup_size", 128), ("bits", 8), ("rows", 0)],
            &[("workgroup_size", 128), ("bits", 8), ("rows", 1)],
        ],
    ],
];
// [workgroup][bits]
const ROWS: [[Constants; 2]; 3] = [
    [
        &[("workgroup_size", 32), ("bits", 4)],
        &[("workgroup_size", 32), ("bits", 8)],
    ],
    [
        &[("workgroup_size", 64), ("bits", 4)],
        &[("workgroup_size", 64), ("bits", 8)],
    ],
    [
        &[("workgroup_size", 128), ("bits", 4)],
        &[("workgroup_size", 128), ("bits", 8)],
    ],
];
// [workgroup][bits][four slots, eight slots, fixed eight][offsets]
const SELECT_PLANES: [[[[Constants; 2]; 3]; 2]; 3] = [
    [
        [
            [
                &[("workgroup_size", 32), ("bits", 4), ("slots", 4), ("fixed", 0), ("offsets", 0)],
                &[("workgroup_size", 32), ("bits", 4), ("slots", 4), ("fixed", 0), ("offsets", 1)],
            ],
            [
                &[("workgroup_size", 32), ("bits", 4), ("slots", 8), ("fixed", 0), ("offsets", 0)],
                &[("workgroup_size", 32), ("bits", 4), ("slots", 8), ("fixed", 0), ("offsets", 1)],
            ],
            [
                &[("workgroup_size", 32), ("bits", 4), ("slots", 8), ("fixed", 1), ("offsets", 0)],
                &[("workgroup_size", 32), ("bits", 4), ("slots", 8), ("fixed", 1), ("offsets", 1)],
            ],
        ],
        [
            [
                &[("workgroup_size", 32), ("bits", 8), ("slots", 4), ("fixed", 0), ("offsets", 0)],
                &[("workgroup_size", 32), ("bits", 8), ("slots", 4), ("fixed", 0), ("offsets", 1)],
            ],
            [
                &[("workgroup_size", 32), ("bits", 8), ("slots", 8), ("fixed", 0), ("offsets", 0)],
                &[("workgroup_size", 32), ("bits", 8), ("slots", 8), ("fixed", 0), ("offsets", 1)],
            ],
            [
                &[("workgroup_size", 32), ("bits", 8), ("slots", 8), ("fixed", 1), ("offsets", 0)],
                &[("workgroup_size", 32), ("bits", 8), ("slots", 8), ("fixed", 1), ("offsets", 1)],
            ],
        ],
    ],
    [
        [
            [
                &[("workgroup_size", 64), ("bits", 4), ("slots", 4), ("fixed", 0), ("offsets", 0)],
                &[("workgroup_size", 64), ("bits", 4), ("slots", 4), ("fixed", 0), ("offsets", 1)],
            ],
            [
                &[("workgroup_size", 64), ("bits", 4), ("slots", 8), ("fixed", 0), ("offsets", 0)],
                &[("workgroup_size", 64), ("bits", 4), ("slots", 8), ("fixed", 0), ("offsets", 1)],
            ],
            [
                &[("workgroup_size", 64), ("bits", 4), ("slots", 8), ("fixed", 1), ("offsets", 0)],
                &[("workgroup_size", 64), ("bits", 4), ("slots", 8), ("fixed", 1), ("offsets", 1)],
            ],
        ],
        [
            [
                &[("workgroup_size", 64), ("bits", 8), ("slots", 4), ("fixed", 0), ("offsets", 0)],
                &[("workgroup_size", 64), ("bits", 8), ("slots", 4), ("fixed", 0), ("offsets", 1)],
            ],
            [
                &[("workgroup_size", 64), ("bits", 8), ("slots", 8), ("fixed", 0), ("offsets", 0)],
                &[("workgroup_size", 64), ("bits", 8), ("slots", 8), ("fixed", 0), ("offsets", 1)],
            ],
            [
                &[("workgroup_size", 64), ("bits", 8), ("slots", 8), ("fixed", 1), ("offsets", 0)],
                &[("workgroup_size", 64), ("bits", 8), ("slots", 8), ("fixed", 1), ("offsets", 1)],
            ],
        ],
    ],
    [
        [
            [
                &[("workgroup_size", 128), ("bits", 4), ("slots", 4), ("fixed", 0), ("offsets", 0)],
                &[("workgroup_size", 128), ("bits", 4), ("slots", 4), ("fixed", 0), ("offsets", 1)],
            ],
            [
                &[("workgroup_size", 128), ("bits", 4), ("slots", 8), ("fixed", 0), ("offsets", 0)],
                &[("workgroup_size", 128), ("bits", 4), ("slots", 8), ("fixed", 0), ("offsets", 1)],
            ],
            [
                &[("workgroup_size", 128), ("bits", 4), ("slots", 8), ("fixed", 1), ("offsets", 0)],
                &[("workgroup_size", 128), ("bits", 4), ("slots", 8), ("fixed", 1), ("offsets", 1)],
            ],
        ],
        [
            [
                &[("workgroup_size", 128), ("bits", 8), ("slots", 4), ("fixed", 0), ("offsets", 0)],
                &[("workgroup_size", 128), ("bits", 8), ("slots", 4), ("fixed", 0), ("offsets", 1)],
            ],
            [
                &[("workgroup_size", 128), ("bits", 8), ("slots", 8), ("fixed", 0), ("offsets", 0)],
                &[("workgroup_size", 128), ("bits", 8), ("slots", 8), ("fixed", 0), ("offsets", 1)],
            ],
            [
                &[("workgroup_size", 128), ("bits", 8), ("slots", 8), ("fixed", 1), ("offsets", 0)],
                &[("workgroup_size", 128), ("bits", 8), ("slots", 8), ("fixed", 1), ("offsets", 1)],
            ],
        ],
    ],
];
// [bits][device_index]
const GET_ROW: [[Constants; 2]; 2] = [
    [
        &[("bits", 4), ("device_index", 0)],
        &[("bits", 4), ("device_index", 1)],
    ],
    [
        &[("bits", 8), ("device_index", 0)],
        &[("bits", 8), ("device_index", 1)],
    ],
];

/// The block size for a row of `qparams_per_row` groups: one group per thread
/// up to 128 threads.
fn workgroup(qparams_per_row: u32) -> usize {
    match qparams_per_row {
        0..=32 => 0,
        33..=64 => 1,
        _ => 2,
    }
}

fn bits_index(bits: u32) -> Option<usize> {
    match bits {
        4 => Some(0),
        8 => Some(1),
        _ => None,
    }
}

fn aligned16<T>(p: *const T) -> bool {
    p as usize & 15 == 0
}

/// Every kernel and specialisation of this module.
pub fn affine_kernel_variants() -> Vec<(&'static str, Constants)> {
    let mut all = Vec::new();
    for w in 0..3 {
        for b in 0..2 {
            all.extend(QMV[w][b].iter().map(|&c| ("affine_qmv", c)));
            all.extend(SELECT_PLANE[w][b].iter().map(|&c| ("affine_select_plane", c)));
            all.push(("affine_qmv_rows", ROWS[w][b]));
            all.push(("affine_q8_1_qmv", ROWS[w][b]));
            all.extend(SELECT_PLANES[w][b].iter().flatten().map(|&c| ("affine_select_planes", c)));
        }
    }
    all.extend(GET_ROW.iter().flatten().map(|&c| ("affine_get_row", c)));
    all
}

/// Compiles and loads every variant, so a graph capture never meets a first
/// compile.
pub fn preload_affine_kernels(ordinal: i32) -> Result<(), String> {
    let cache = AFFINE.device(ordinal)?;
    for (name, constants) in affine_kernel_variants() {
        cache.module(name, constants, std::ptr::null_mut())?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
unsafe fn qmv(
    mode: usize, input: *const u16, weights: *const u32, scales: *const u16, biases: *const u16, out: u64,
    n_in: u32, weight_words_per_row: u32, qparams_per_row: u32, out_rows: u32, bits: u32, stream: cudaStream_t,
) -> cudaError_t {
    let Some(b) = bits_index(bits) else { return 1 };
    // A zero grid is cudaErrorInvalidValue, as a runtime launch reports it.
    if out_rows == 0 { return 1 }
    let aligned = aligned16(input) && aligned16(weights) && weight_words_per_row % 4 == 0;
    let constants = QMV[workgroup(qparams_per_row)][b][mode];
    AFFINE.run(|cache| {
        cache.dispatch("affine_qmv", constants, [out_rows, 1, 1], stream, |a| {
            a.buffer("input", input as u64).buffer("input4", input as u64).buffer("weights", weights as u64)
                .buffer("weights4", weights as u64).buffer("scales", scales as u64).buffer("biases", biases as u64)
                .buffer("out", out).buffer("out16", out).u32("n_in", n_in)
                .u32("weight_words_per_row", weight_words_per_row).u32("qparams_per_row", qparams_per_row)
                .u32("aligned16", u32::from(aligned))
        })
    })
}

/// bf16 GEMV: the sum of bf16-truncated group terms, stored as bf16.
#[allow(clippy::too_many_arguments)]
pub unsafe fn affine_qmv_bf16(
    input_bf16_words: *const u16, packed_weights_u32: *const u32, scales_bf16_words: *const u16,
    biases_bf16_words: *const u16, output_bf16_words: *mut u16, n_in: u32, weight_words_per_row: u32,
    qparams_per_row: u32, out_rows: u32, bits: u32, stream: cudaStream_t,
) -> cudaError_t {
    unsafe {
        qmv(0, input_bf16_words, packed_weights_u32, scales_bf16_words, biases_bf16_words,
            output_bf16_words as u64, n_in, weight_words_per_row, qparams_per_row, out_rows, bits, stream)
    }
}

/// [`affine_qmv_bf16`] with the bf16-truncated result stored as f32.
#[allow(clippy::too_many_arguments)]
pub unsafe fn affine_qmv_f32(
    input_bf16_words: *const u16, packed_weights_u32: *const u32, scales_bf16_words: *const u16,
    biases_bf16_words: *const u16, output_f32: *mut f32, n_in: u32, weight_words_per_row: u32,
    qparams_per_row: u32, out_rows: u32, bits: u32, stream: cudaStream_t,
) -> cudaError_t {
    unsafe {
        qmv(1, input_bf16_words, packed_weights_u32, scales_bf16_words, biases_bf16_words, output_f32 as u64,
            n_in, weight_words_per_row, qparams_per_row, out_rows, bits, stream)
    }
}

/// Exact f32 GEMV: every group term and the row sum in rounded f32.
#[allow(clippy::too_many_arguments)]
pub unsafe fn affine_qmv_f32_precise(
    input_bf16_words: *const u16, packed_weights_u32: *const u32, scales_bf16_words: *const u16,
    biases_bf16_words: *const u16, output_f32: *mut f32, n_in: u32, weight_words_per_row: u32,
    qparams_per_row: u32, out_rows: u32, bits: u32, stream: cudaStream_t,
) -> cudaError_t {
    unsafe {
        qmv(2, input_bf16_words, packed_weights_u32, scales_bf16_words, biases_bf16_words, output_f32 as u64,
            n_in, weight_words_per_row, qparams_per_row, out_rows, bits, stream)
    }
}

/// [`affine_qmv_f32_precise`] for `input_rows` input rows; `output_f32` is
/// `[input_rows, out_rows]`.
#[allow(clippy::too_many_arguments)]
pub unsafe fn affine_qmv_f32_rows_precise(
    input_bf16_words: *const u16, packed_weights_u32: *const u32, scales_bf16_words: *const u16,
    biases_bf16_words: *const u16, output_f32: *mut f32, n_in: u32, weight_words_per_row: u32,
    qparams_per_row: u32, out_rows: u32, input_rows: u32, bits: u32, stream: cudaStream_t,
) -> cudaError_t {
    if n_in == 0 || out_rows == 0 || input_rows == 0 { return 0 }
    let Some(b) = bits_index(bits) else { return 1 };
    let tiles = input_rows.div_ceil(8);
    if tiles > 65535 { return 9 }
    let aligned = aligned16(input_bf16_words) && n_in % 8 == 0;
    let constants = ROWS[workgroup(qparams_per_row)][b];
    AFFINE.run(|cache| {
        cache.dispatch("affine_qmv_rows", constants, [out_rows, tiles, 1], stream, |a| {
            a.buffer("input", input_bf16_words as u64).buffer("input4", input_bf16_words as u64)
                .buffer("weights", packed_weights_u32 as u64).buffer("scales", scales_bf16_words as u64)
                .buffer("biases", biases_bf16_words as u64).buffer("out", output_f32 as u64).u32("n_in", n_in)
                .u32("weight_words_per_row", weight_words_per_row).u32("qparams_per_row", qparams_per_row)
                .u32("out_rows", out_rows).u32("input_rows", input_rows).u32("aligned16", u32::from(aligned))
        })
    })
}

/// Exact f32 GEMV against a Q8_1-quantized copy of the input (36-byte
/// blocks of 32); the bf16 input gives the group sums. `n_in` must be a
/// multiple of 64.
#[allow(clippy::too_many_arguments)]
pub unsafe fn affine_q8_1_qmv_f32_precise(
    input_bf16_words: *const u16, input_q8_1_bytes: *const u8, packed_weights_u32: *const u32,
    scales_bf16_words: *const u16, biases_bf16_words: *const u16, output_f32: *mut f32, n_in: u32,
    weight_words_per_row: u32, qparams_per_row: u32, out_rows: u32, bits: u32, stream: cudaStream_t,
) -> cudaError_t {
    if n_in % 64 != 0 { return 1 }
    let Some(b) = bits_index(bits) else { return 1 };
    if out_rows == 0 { return 1 }
    if input_q8_1_bytes as usize & 3 != 0 { return 1 }
    let aligned = aligned16(input_bf16_words) && aligned16(packed_weights_u32) && weight_words_per_row % 4 == 0;
    let constants = ROWS[workgroup(qparams_per_row)][b];
    AFFINE.run(|cache| {
        cache.dispatch("affine_q8_1_qmv", constants, [out_rows, 1, 1], stream, |a| {
            a.buffer("input", input_bf16_words as u64).buffer("input4", input_bf16_words as u64)
                .buffer("input_q8", input_q8_1_bytes as u64).buffer("weights", packed_weights_u32 as u64)
                .buffer("weights4", packed_weights_u32 as u64).buffer("scales", scales_bf16_words as u64)
                .buffer("biases", biases_bf16_words as u64).buffer("out", output_f32 as u64).u32("n_in", n_in)
                .u32("weight_words_per_row", weight_words_per_row).u32("qparams_per_row", qparams_per_row)
                .u32("aligned16", u32::from(aligned))
        })
    })
}

#[allow(clippy::too_many_arguments)]
unsafe fn select_plane(
    rows: bool, input: *const u16, weights: *const u32, scales: *const u16, biases: *const u16,
    planes: *const u32, plane_stride: u32, plane_slot: u32, out: *mut f32, n_in: u32, weight_words_per_row: u32,
    qparams_per_row: u32, out_rows: u32, input_rows: u32, weight_words_per_plane: u32,
    qparams_words_per_plane: u32, plane_count: u32, bits: u32, stream: cudaStream_t,
) -> cudaError_t {
    if out_rows == 0 || input_rows == 0 { return 0 }
    let Some(b) = bits_index(bits) else { return 1 };
    if input_rows > 65535 { return 9 }
    let aligned = aligned16(input) && aligned16(weights) && weight_words_per_row % 4 == 0
        && weight_words_per_plane % 4 == 0 && (!rows || n_in % 8 == 0);
    let constants = SELECT_PLANE[workgroup(qparams_per_row)][b][usize::from(rows)];
    AFFINE.run(|cache| {
        cache.dispatch("affine_select_plane", constants, [out_rows, input_rows, 1], stream, |a| {
            a.buffer("input", input as u64).buffer("input4", input as u64).buffer("weights", weights as u64)
                .buffer("weights4", weights as u64).buffer("scales", scales as u64).buffer("biases", biases as u64)
                .buffer("planes", planes as u64).buffer("out", out as u64).u32("n_in", n_in)
                .u32("weight_words_per_row", weight_words_per_row).u32("qparams_per_row", qparams_per_row)
                .u32("out_rows", out_rows).u32("weight_words_per_plane", weight_words_per_plane)
                .u32("qparams_words_per_plane", qparams_words_per_plane).u32("plane_count", plane_count)
                .u32("plane_slot", plane_slot).u32("plane_stride", plane_stride).u32("aligned16", u32::from(aligned))
        })
    })
}

/// Exact f32 GEMV against plane `plane_indices_u32[plane_slot]` of a
/// stacked weight tensor; an out-of-range plane yields zeros.
#[allow(clippy::too_many_arguments)]
pub unsafe fn affine_qmv_f32_select_plane_precise(
    input_bf16_words: *const u16, packed_weights_u32: *const u32, scales_bf16_words: *const u16,
    biases_bf16_words: *const u16, plane_indices_u32: *const u32, plane_slot: u32, output_f32: *mut f32,
    n_in: u32, weight_words_per_row: u32, qparams_per_row: u32, out_rows: u32, weight_words_per_plane: u32,
    qparams_words_per_plane: u32, plane_count: u32, bits: u32, stream: cudaStream_t,
) -> cudaError_t {
    unsafe {
        select_plane(false, input_bf16_words, packed_weights_u32, scales_bf16_words, biases_bf16_words,
            plane_indices_u32, 0, plane_slot, output_f32, n_in, weight_words_per_row, qparams_per_row, out_rows, 1,
            weight_words_per_plane, qparams_words_per_plane, plane_count, bits, stream)
    }
}

/// [`affine_qmv_f32_select_plane_precise`] per input row, each with its own
/// row of plane indices; `output_f32` is `[input_rows, out_rows]`.
#[allow(clippy::too_many_arguments)]
pub unsafe fn affine_qmv_f32_select_plane_rows_precise(
    input_bf16_words: *const u16, packed_weights_u32: *const u32, scales_bf16_words: *const u16,
    biases_bf16_words: *const u16, plane_indices_u32: *const u32, plane_indices_row_stride: u32,
    plane_slot: u32, output_f32: *mut f32, n_in: u32, weight_words_per_row: u32, qparams_per_row: u32,
    out_rows: u32, input_rows: u32, weight_words_per_plane: u32, qparams_words_per_plane: u32,
    plane_count: u32, bits: u32, stream: cudaStream_t,
) -> cudaError_t {
    unsafe {
        select_plane(true, input_bf16_words, packed_weights_u32, scales_bf16_words, biases_bf16_words,
            plane_indices_u32, plane_indices_row_stride, plane_slot, output_f32, n_in, weight_words_per_row,
            qparams_per_row, out_rows, input_rows, weight_words_per_plane, qparams_words_per_plane, plane_count,
            bits, stream)
    }
}

/// `form`: 0 for up to four selected planes, 1 for up to eight, 2 for
/// exactly eight known-valid planes.
#[allow(clippy::too_many_arguments)]
unsafe fn select_planes(
    form: usize, input: *const u16, input_words_per_slot: Option<u32>, weights: *const u32, scales: *const u16,
    biases: *const u16, planes: *const u32, selected_count: u32, out: *mut f32, n_in: u32,
    weight_words_per_row: u32, qparams_per_row: u32, out_rows: u32, weight_words_per_plane: u32,
    qparams_words_per_plane: u32, plane_count: u32, bits: u32, stream: cudaStream_t,
) -> cudaError_t {
    let Some(b) = bits_index(bits) else { return 1 };
    let offsets = input_words_per_slot.is_some();
    let slot_words = input_words_per_slot.unwrap_or(0);
    let aligned = aligned16(input) && (slot_words & 7) == 0;
    let constants = SELECT_PLANES[workgroup(qparams_per_row)][b][form][usize::from(offsets)];
    AFFINE.run(|cache| {
        cache.dispatch("affine_select_planes", constants, [out_rows, 1, 1], stream, |a| {
            a.buffer("input", input as u64).buffer("input4", input as u64).buffer("weights", weights as u64)
                .buffer("scales", scales as u64).buffer("biases", biases as u64).buffer("planes", planes as u64)
                .buffer("out", out as u64).u32("n_in", n_in).u32("weight_words_per_row", weight_words_per_row)
                .u32("qparams_per_row", qparams_per_row).u32("out_rows", out_rows)
                .u32("weight_words_per_plane", weight_words_per_plane)
                .u32("qparams_words_per_plane", qparams_words_per_plane).u32("plane_count", plane_count)
                .u32("selected_count", selected_count).u32("input_words_per_slot", slot_words)
                .u32("aligned16", u32::from(aligned))
        })
    })
}

/// Exact f32 GEMV of one input against up to eight planes picked on device;
/// `output_f32` is `[selected_count, out_rows]`, zeros for an out-of-range
/// plane.
#[allow(clippy::too_many_arguments)]
pub unsafe fn affine_qmv_f32_select_planes_precise(
    input_bf16_words: *const u16, packed_weights_u32: *const u32, scales_bf16_words: *const u16,
    biases_bf16_words: *const u16, plane_indices_u32: *const u32, selected_count: u32, output_f32: *mut f32,
    n_in: u32, weight_words_per_row: u32, qparams_per_row: u32, out_rows: u32, weight_words_per_plane: u32,
    qparams_words_per_plane: u32, plane_count: u32, bits: u32, stream: cudaStream_t,
) -> cudaError_t {
    if out_rows == 0 || selected_count == 0 { return 0 }
    if selected_count > 8 { return 1 }
    unsafe {
        select_planes(usize::from(selected_count > 4), input_bf16_words, None, packed_weights_u32,
            scales_bf16_words, biases_bf16_words, plane_indices_u32, selected_count, output_f32, n_in,
            weight_words_per_row, qparams_per_row, out_rows, weight_words_per_plane, qparams_words_per_plane,
            plane_count, bits, stream)
    }
}

/// [`affine_qmv_f32_select_planes_precise`] for exactly eight planes the
/// caller guarantees are in range.
#[allow(clippy::too_many_arguments)]
pub unsafe fn affine_qmv_f32_select_planes_fixed8_known_valid_precise(
    input_bf16_words: *const u16, packed_weights_u32: *const u32, scales_bf16_words: *const u16,
    biases_bf16_words: *const u16, plane_indices_u32: *const u32, output_f32: *mut f32, n_in: u32,
    weight_words_per_row: u32, qparams_per_row: u32, out_rows: u32, weight_words_per_plane: u32,
    qparams_words_per_plane: u32, bits: u32, stream: cudaStream_t,
) -> cudaError_t {
    if out_rows == 0 { return 0 }
    unsafe {
        select_planes(2, input_bf16_words, None, packed_weights_u32, scales_bf16_words, biases_bf16_words,
            plane_indices_u32, 8, output_f32, n_in, weight_words_per_row, qparams_per_row, out_rows,
            weight_words_per_plane, qparams_words_per_plane, 0, bits, stream)
    }
}

/// [`affine_qmv_f32_select_planes_precise`] with slot k reading input row k
/// (`input_words_per_slot` bf16 words apart).
#[allow(clippy::too_many_arguments)]
pub unsafe fn affine_qmv_f32_select_planes_input_offsets_precise(
    input_bf16_words: *const u16, input_words_per_slot: u32, packed_weights_u32: *const u32,
    scales_bf16_words: *const u16, biases_bf16_words: *const u16, plane_indices_u32: *const u32,
    selected_count: u32, output_f32: *mut f32, n_in: u32, weight_words_per_row: u32, qparams_per_row: u32,
    out_rows: u32, weight_words_per_plane: u32, qparams_words_per_plane: u32, plane_count: u32, bits: u32,
    stream: cudaStream_t,
) -> cudaError_t {
    if out_rows == 0 || selected_count == 0 { return 0 }
    if selected_count > 8 { return 1 }
    unsafe {
        select_planes(usize::from(selected_count > 4), input_bf16_words, Some(input_words_per_slot),
            packed_weights_u32, scales_bf16_words, biases_bf16_words, plane_indices_u32, selected_count,
            output_f32, n_in, weight_words_per_row, qparams_per_row, out_rows, weight_words_per_plane,
            qparams_words_per_plane, plane_count, bits, stream)
    }
}

/// [`affine_qmv_f32_select_planes_input_offsets_precise`] for exactly eight
/// known-valid planes.
#[allow(clippy::too_many_arguments)]
pub unsafe fn affine_qmv_f32_select_planes_input_offsets_fixed8_known_valid_precise(
    input_bf16_words: *const u16, input_words_per_slot: u32, packed_weights_u32: *const u32,
    scales_bf16_words: *const u16, biases_bf16_words: *const u16, plane_indices_u32: *const u32,
    output_f32: *mut f32, n_in: u32, weight_words_per_row: u32, qparams_per_row: u32, out_rows: u32,
    weight_words_per_plane: u32, qparams_words_per_plane: u32, bits: u32, stream: cudaStream_t,
) -> cudaError_t {
    if out_rows == 0 { return 0 }
    unsafe {
        select_planes(2, input_bf16_words, Some(input_words_per_slot), packed_weights_u32, scales_bf16_words,
            biases_bf16_words, plane_indices_u32, 8, output_f32, n_in, weight_words_per_row, qparams_per_row,
            out_rows, weight_words_per_plane, qparams_words_per_plane, 0, bits, stream)
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn get_row(
    weights: *const u32, scales: *const u16, biases: *const u16, out: *mut f32, weight_words_per_row: u32,
    qparams_per_row: u32, row_index: u32, row_device: *const u32, bits: u32, stream: cudaStream_t,
) -> cudaError_t {
    let Some(b) = bits_index(bits) else { return 1 };
    let out_cols = weight_words_per_row.wrapping_mul(32 / bits);
    if out_cols == 0 { return 1 }
    let device = !row_device.is_null();
    AFFINE.run(|cache| {
        cache.dispatch("affine_get_row", GET_ROW[b][usize::from(device)], [out_cols.div_ceil(256), 1, 1], stream, |a| {
            a.buffer("weights", weights as u64).buffer("scales", scales as u64).buffer("biases", biases as u64)
                .buffer("row_device", if device { row_device as u64 } else { weights as u64 })
                .buffer("out", out as u64).u32("weight_words_per_row", weight_words_per_row)
                .u32("qparams_per_row", qparams_per_row).u32("row_index", row_index).u32("out_cols", out_cols)
        })
    })
}

/// Row `row_index`, dequantized and bf16-truncated, as f32.
#[allow(clippy::too_many_arguments)]
pub unsafe fn affine_get_row_f32(
    packed_weights_u32: *const u32, scales_bf16_words: *const u16, biases_bf16_words: *const u16,
    output_f32: *mut f32, weight_words_per_row: u32, qparams_per_row: u32, row_index: u32, bits: u32,
    stream: cudaStream_t,
) -> cudaError_t {
    unsafe {
        get_row(packed_weights_u32, scales_bf16_words, biases_bf16_words, output_f32, weight_words_per_row,
            qparams_per_row, row_index, std::ptr::null(), bits, stream)
    }
}

/// [`affine_get_row_f32`] with the row index read on device.
#[allow(clippy::too_many_arguments)]
pub unsafe fn affine_get_row_f32_device_u32(
    packed_weights_u32: *const u32, scales_bf16_words: *const u16, biases_bf16_words: *const u16,
    output_f32: *mut f32, weight_words_per_row: u32, qparams_per_row: u32, row_index_device_u32: *const u32,
    bits: u32, stream: cudaStream_t,
) -> cudaError_t {
    if row_index_device_u32.is_null() { return 1 }
    unsafe {
        get_row(packed_weights_u32, scales_bf16_words, biases_bf16_words, output_f32, weight_words_per_row,
            qparams_per_row, 0, row_index_device_u32, bits, stream)
    }
}
