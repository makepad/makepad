//! u128 and i128 to floating point, for the web runtime (web_runtime.rs) and the exports of
//! compiler_builtins.

// Construct IEEE bits with a single round-to-nearest, ties-to-even step. Converting
// the two limbs separately (or going through f64 for f32) can double round. Do not
// use a u128-to-float cast here: lowering that cast calls these very helpers.
pub fn wide_float_bits(signed: u64, lo: u64, hi: u64, precision: u32, bias: u32) -> u64 {
    let negative = signed != 0 && hi >> 63 != 0;
    let mut magnitude = ((hi as u128) << 64) | lo as u128;
    if negative { magnitude = (!magnitude).wrapping_add(1); }
    if magnitude == 0 { return 0; }
    let bits = 128 - magnitude.leading_zeros();
    let mut exponent = bits - 1 + bias;
    let mut significand;
    if bits <= precision {
        significand = (magnitude as u64) << (precision - bits);
    } else {
        let shift = bits - precision;
        significand = (magnitude >> shift) as u64;
        let half = 1u128 << (shift - 1);
        let remainder = magnitude & ((half << 1) - 1);
        if remainder > half || (remainder == half && significand & 1 != 0) {
            significand += 1;
            if significand == 1u64 << precision {
                significand >>= 1;
                exponent += 1;
            }
        }
    }
    let fraction = significand & ((1u64 << (precision - 1)) - 1);
    let sign_shift = if precision == 24 { 31 } else { 63 };
    ((negative as u64) << sign_shift) | ((exponent as u64) << (precision - 1)) | fraction
}
