//! Framebuffer comparison, WPT fuzzy matching and PPM encoding.

use crate::software::RgbaFramebuffer;
use makepad_web_types::Color;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PixelDiff {
    pub width: u32,
    pub height: u32,
    pub total_pixels: u32,
    pub diff_pixels: u32,
    pub max_channel_delta: u8,
    /// `[min_x, min_y, max_x, max_y]`, inclusive, of the differing pixels.
    pub diff_bbox: Option<[u32; 4]>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FuzzyRange {
    pub min: u32,
    pub max: u32,
}

impl FuzzyRange {
    fn contains(self, v: u32) -> bool {
        self.min <= v && v <= self.max
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FuzzySpec {
    pub max_difference: FuzzyRange,
    pub total_pixels: FuzzyRange,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FuzzyRule {
    /// `None` applies to every reference; `Some(href)` to the one it names.
    pub ref_href: Option<String>,
    pub spec: FuzzySpec,
}

impl FuzzySpec {
    pub const EXACT: Self = Self {
        max_difference: FuzzyRange { min: 0, max: 0 },
        total_pixels: FuzzyRange { min: 0, max: 0 },
    };

    /// True when both the largest channel difference and the number of
    /// differing pixels fall in their ranges, or when zero pixels differ
    /// and the rule permits zero differing pixels.
    pub fn matches(&self, diff: &PixelDiff) -> bool {
        (diff.diff_pixels == 0 && self.total_pixels.min == 0)
            || (self.max_difference.contains(diff.max_channel_delta as u32)
                && self.total_pixels.contains(diff.diff_pixels))
    }
}

fn parse_range(s: &str) -> Option<FuzzyRange> {
    let s = s.trim();
    let (min, max) = match s.split_once('-') {
        Some((a, b)) => (a.trim().parse().ok()?, b.trim().parse().ok()?),
        None => {
            let v = s.parse().ok()?;
            (v, v)
        }
    };
    (min <= max).then_some(FuzzyRange { min, max })
}

/// Parses `<meta name="fuzzy" content>`: `[ref:]` then two ranges
/// (`maxDifference` and `totalPixels`), positional or keyed, separated by `;`.
/// A range is `N` (exactly N) or `N-M`.
pub fn parse_fuzzy_meta(content: &str) -> Option<FuzzyRule> {
    let content = content.trim();
    let (ref_href, body) = match content.split_once(':') {
        Some((r, body)) if !r.contains('=') && !r.contains(';') => (Some(r.trim().to_owned()), body),
        _ => (None, content),
    };
    let mut ranges: [Option<FuzzyRange>; 2] = [None, None];
    let parts: Vec<&str> = body.split(';').map(str::trim).filter(|p| !p.is_empty()).collect();
    if parts.len() != 2 {
        return None;
    }
    for (i, part) in parts.iter().enumerate() {
        let (slot, value) = match part.split_once('=') {
            Some((k, v)) if k.trim() == "maxDifference" => (0, v),
            Some((k, v)) if k.trim() == "totalPixels" => (1, v),
            Some(_) => return None,
            None => (i, *part),
        };
        if ranges[slot].is_some() {
            return None;
        }
        ranges[slot] = Some(parse_range(value)?);
    }
    Some(FuzzyRule { ref_href, spec: FuzzySpec { max_difference: ranges[0]?, total_pixels: ranges[1]? } })
}

/// Compares two framebuffers pixel by pixel; different sizes differ everywhere.
pub fn diff_framebuffers(a: &RgbaFramebuffer, b: &RgbaFramebuffer) -> PixelDiff {
    let (w, h) = (a.width.max(b.width), a.height.max(b.height));
    let mut d = PixelDiff { width: w, height: h, total_pixels: w * h, ..PixelDiff::default() };
    if a.width != b.width || a.height != b.height {
        d.diff_pixels = w * h;
        d.max_channel_delta = 255;
        d.diff_bbox = (w > 0 && h > 0).then_some([0, 0, w - 1, h - 1]);
        return d;
    }
    for (i, (pa, pb)) in a.rgba.chunks_exact(4).zip(b.rgba.chunks_exact(4)).enumerate() {
        let delta = pa.iter().zip(pb).map(|(x, y)| x.abs_diff(*y)).max().unwrap_or(0);
        if delta == 0 {
            continue;
        }
        let (x, y) = (i as u32 % w, i as u32 / w);
        d.diff_pixels += 1;
        d.max_channel_delta = d.max_channel_delta.max(delta);
        let bb = d.diff_bbox.get_or_insert([x, y, x, y]);
        *bb = [bb[0].min(x), bb[1].min(y), bb[2].max(x), bb[3].max(y)];
    }
    d
}

/// The reference `b` dimmed to a third, with every pixel where `a` differs in magenta.
pub fn render_diff_image(a: &RgbaFramebuffer, b: &RgbaFramebuffer) -> RgbaFramebuffer {
    let mut out = RgbaFramebuffer::new(a.width.max(b.width), a.height.max(b.height), Color::WHITE);
    for y in 0..out.height {
        for x in 0..out.width {
            let (pa, pb) = (a.pixel(x, y), b.pixel(x, y));
            let c = if pa != pb {
                Color::rgb(255, 0, 255)
            } else {
                let dim = |v: u8| 170 + v / 3;
                Color::rgb(dim(pb.r), dim(pb.g), dim(pb.b))
            };
            let i = (y as usize * out.width as usize + x as usize) * 4;
            out.rgba[i..i + 4].copy_from_slice(&[c.r, c.g, c.b, 255]);
        }
    }
    out
}

/// Binary PPM (`P6`) of the colour channels.
pub fn encode_ppm(fb: &RgbaFramebuffer) -> Vec<u8> {
    let mut out = format!("P6\n{} {}\n255\n", fb.width, fb.height).into_bytes();
    for p in fb.rgba.chunks_exact(4) {
        out.extend_from_slice(&p[..3]);
    }
    out
}
