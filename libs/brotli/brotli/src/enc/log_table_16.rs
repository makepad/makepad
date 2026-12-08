use crate::enc::floatX;

#[cfg(not(all(feature = "float64", feature = "std")))]
static LOGS_16_F32_LE: &[u8; 65536 * 4] = include_bytes!("log_table_16_f32.bin");

#[inline(always)]
pub fn log2_u16(v: u16) -> floatX {
    #[cfg(all(feature = "float64", feature = "std"))]
    {
        if v == 0 {
            0.0
        } else {
            (v as f64).log2()
        }
    }
    #[cfg(not(all(feature = "float64", feature = "std")))]
    {
        let start = usize::from(v) * 4;
        let f = f32::from_le_bytes([
            LOGS_16_F32_LE[start],
            LOGS_16_F32_LE[start + 1],
            LOGS_16_F32_LE[start + 2],
            LOGS_16_F32_LE[start + 3],
        ]);
        #[cfg(all(feature = "float64", not(feature = "std")))]
        {
            f as f64
        }
        #[cfg(not(feature = "float64"))]
        {
            f
        }
    }
}
