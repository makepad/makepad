//! The atlas against an independent rasterization of the same outlines.
use ab_glyph_rasterizer::{point, Point, Rasterizer};
use makepad_os_boot_font::ATLAS;
use ttf_parser::{Face, OutlineBuilder};

struct Outline {
    pen: Point,
    start: Point,
    scale: f32,
    baseline: f32,
    raster: Rasterizer,
}

impl Outline {
    fn at(&self, x: f32, y: f32) -> Point {
        point(2.0 + x * self.scale, self.baseline - y * self.scale)
    }
}

impl OutlineBuilder for Outline {
    fn move_to(&mut self, x: f32, y: f32) {
        self.pen = self.at(x, y);
        self.start = self.pen;
    }
    fn line_to(&mut self, x: f32, y: f32) {
        let p = self.at(x, y);
        self.raster.draw_line(self.pen, p);
        self.pen = p;
    }
    fn quad_to(&mut self, a: f32, b: f32, x: f32, y: f32) {
        let p = self.at(x, y);
        self.raster.draw_quad(self.pen, self.at(a, b), p);
        self.pen = p;
    }
    fn curve_to(&mut self, a: f32, b: f32, c: f32, d: f32, x: f32, y: f32) {
        let p = self.at(x, y);
        self.raster.draw_cubic(self.pen, self.at(a, b), self.at(c, d), p);
        self.pen = p;
    }
    fn close(&mut self) {
        self.raster.draw_line(self.pen, self.start);
        self.pen = self.start;
    }
}

#[test]
fn atlas_matches_the_outline_rasterizer() {
    let resources = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../widgets/resources");
    let font = std::fs::read(format!("{resources}/IBMPlexSans-Text.ttf")).unwrap();
    let face = Face::parse(&font, 0).unwrap();
    let mut atlas = vec![0u8; 4 * 95 * 4];
    for (size, em) in [15., 28., 40., 52.].into_iter().enumerate() {
        let scale = em / f32::from(face.units_per_em());
        let height = (size + 1) * 16;
        for ch in b' '..=b'~' {
            let slot = (95 * size + usize::from(ch - b' ')) * 4;
            let id = face.glyph_index(char::from(ch)).unwrap();
            let advance = (f32::from(face.glyph_hor_advance(id).unwrap()) * scale).round() as usize;
            let width = advance + 4;
            let mut glyph = Outline {
                pen: point(0., 0.), start: point(0., 0.), scale,
                baseline: (height as f32 * 0.5 + 0.33 * em).round(),
                raster: Rasterizer::new(width, height),
            };
            face.outline_glyph(id, &mut glyph);
            let offset = atlas.len();
            atlas[slot..slot+4].copy_from_slice(&((offset as u32) << 8 | advance as u32).to_le_bytes());
            atlas.resize(offset + width * height / 2, 0);
            glyph.raster.for_each_pixel(|i, alpha| {
                atlas[offset + i / 2] |= ((alpha.clamp(0., 1.) * 15.).round() as u8) << ((i & 1) * 4);
            });
        }
    }
    atlas.extend_from_slice(&std::fs::read(format!("{resources}/IBMPlexSans-OFL.txt")).unwrap());
    assert_eq!(ATLAS.len(), atlas.len());
    let differing: Vec<_> = (0..atlas.len()).filter(|&i| ATLAS[i] != atlas[i]).collect();
    assert!(differing.is_empty(), "{} bytes differ, first at {:?}", differing.len(), &differing[..differing.len().min(8)]);
}
