//! Synchronous Canvas2D fallback. The host only reads and writes the supplied
//! linear-memory slices and never calls back into wasm.
#[link(wasm_import_module = "env")]
extern "C" {
    fn js_web_glyph_measure(text: u32, len: u32, flags: u32, out: u32) -> u32;
    fn js_web_glyph_rasterize(
        text: u32,
        len: u32,
        em: f32,
        flags: u32,
        meta: u32,
        rgba: u32,
        capacity: u32,
    ) -> u32;
}

pub struct WebRasterizedBitmap {
    pub width: u32,
    pub height: u32,
    pub origin_x_in_dpxs: f32,
    pub origin_y_in_dpxs: f32,
}

pub enum WebRasterizeResult {
    Ready(WebRasterizedBitmap),
    Empty,
    Unavailable,
}

pub fn encode_style_flags(weight: u16, italic: bool, prefer_emoji: bool) -> u32 {
    let weight = if weight == 0 {
        400
    } else {
        weight.clamp(100, 900)
    };
    u32::from(weight) | ((italic as u32) << 16) | ((prefer_emoji as u32) << 17)
}

pub fn web_measure_glyph(
    cluster: &str,
    weight: u16,
    italic: bool,
    prefer_emoji: bool,
) -> Option<f32> {
    let mut advance = 0.0f32;
    let flags = encode_style_flags(weight, italic, prefer_emoji);
    let status = unsafe {
        js_web_glyph_measure(
            cluster.as_ptr() as u32,
            cluster.len() as u32,
            flags,
            &mut advance as *mut f32 as u32,
        )
    };
    (status == 1).then_some(advance)
}

pub fn web_rasterize_glyph(
    cluster: &str,
    dpxs_per_em: f32,
    weight: u16,
    italic: bool,
    prefer_emoji: bool,
    out_rgba: &mut Vec<u8>,
) -> WebRasterizeResult {
    use WebRasterizeResult::*;
    let flags = encode_style_flags(weight, italic, prefer_emoji);
    out_rgba.clear();
    out_rgba.reserve(64 * 1024);
    loop {
        let mut meta = [0u32; 5];
        let status = unsafe {
            js_web_glyph_rasterize(
                cluster.as_ptr() as u32,
                cluster.len() as u32,
                dpxs_per_em,
                flags,
                meta.as_mut_ptr() as u32,
                out_rgba.as_mut_ptr() as u32,
                out_rgba.capacity() as u32,
            )
        };
        let [width, height, x, y, _] = meta;
        if status == 2 {
            return Empty;
        }
        if width == 0 || height == 0 || width > 512 || height > 384 {
            return Unavailable;
        }
        let bytes = (width * height * 4) as usize;
        match status {
            1 if bytes <= out_rgba.capacity() => {
                // OK guarantees the host initialized exactly this prefix.
                unsafe { out_rgba.set_len(bytes) };
                return Ready(WebRasterizedBitmap {
                    width,
                    height,
                    origin_x_in_dpxs: f32::from_bits(x),
                    origin_y_in_dpxs: f32::from_bits(y),
                });
            }
            3 if bytes > out_rgba.capacity() => out_rgba.reserve(bytes),
            _ => return Unavailable,
        }
    }
}
