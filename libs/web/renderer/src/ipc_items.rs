#![forbid(unsafe_code)]
//! Display-list and display-item wire encoding and decoding.

use crate::domain_ipc::{
    put_bool, put_color, put_edges, put_f32, put_font, put_len, put_point, put_radii, put_rect, put_size,
    put_str, put_u64, put_u8, IpcError, Reader,
};
use crate::wt::{
    BlendMode, BorderStyle, CanvasHandle, ClipShape, DecorationStyle, DisplayItem, DisplayList, FilterOp, FormControlKind,
    GradientFill, GradientKind, GradientStop, ImageHandle, PictureRef, ScrollId, SvgHandle, TextDecoration, VideoHandle,
};

fn put_border_style(out: &mut Vec<u8>, s: BorderStyle) {
    put_u8(
        out,
        match s {
            BorderStyle::None => 0,
            BorderStyle::Hidden => 1,
            BorderStyle::Solid => 2,
            BorderStyle::Dashed => 3,
            BorderStyle::Dotted => 4,
            BorderStyle::Double => 5,
        },
    );
}

fn put_opt_f32(out: &mut Vec<u8>, v: Option<f32>) {
    put_bool(out, v.is_some());
    put_f32(out, v.unwrap_or(0.0));
}

fn put_decoration(out: &mut Vec<u8>, d: TextDecoration) {
    put_bool(out, d.underline);
    put_bool(out, d.overline);
    put_bool(out, d.line_through);
    put_color(out, d.color);
    put_u8(
        out,
        match d.style {
            DecorationStyle::Solid => 0,
            DecorationStyle::Double => 1,
            DecorationStyle::Dotted => 2,
            DecorationStyle::Dashed => 3,
            DecorationStyle::Wavy => 4,
        },
    );
    put_opt_f32(out, d.thickness);
    put_opt_f32(out, d.underline_offset);
}

fn put_gradient(out: &mut Vec<u8>, fill: &GradientFill) {
    match fill.kind {
        GradientKind::Linear { angle_deg } => {
            put_u8(out, 0);
            put_f32(out, angle_deg);
        }
        GradientKind::Radial { center, radii } => {
            put_u8(out, 1);
            put_point(out, center);
            put_size(out, radii);
        }
        GradientKind::Conic { center, from_deg } => {
            put_u8(out, 2);
            put_point(out, center);
            put_f32(out, from_deg);
        }
    }
    put_len(out, fill.stops.len());
    for stop in &fill.stops {
        put_f32(out, stop.offset);
        put_color(out, stop.color);
    }
    put_bool(out, fill.repeating);
}

fn put_filter_ops(out: &mut Vec<u8>, ops: &[FilterOp]) {
    put_len(out, ops.len());
    for op in ops {
        match op {
            FilterOp::Blur(sigma) => {
                put_u8(out, 0);
                put_f32(out, *sigma);
            }
            FilterOp::ColorMatrix(m) => {
                put_u8(out, 1);
                for v in m {
                    put_f32(out, *v);
                }
            }
            FilterOp::DropShadow { offset, blur, color } => {
                put_u8(out, 2);
                put_point(out, *offset);
                put_f32(out, *blur);
                put_color(out, *color);
            }
        }
    }
}

fn put_form_control(out: &mut Vec<u8>, kind: &FormControlKind) {
    match kind {
        FormControlKind::Button { label, pressed } => {
            put_u8(out, 0);
            put_str(out, label);
            put_bool(out, *pressed);
        }
        FormControlKind::TextInput { value, placeholder, password, focused, caret } => {
            put_u8(out, 1);
            put_str(out, value);
            put_str(out, placeholder);
            put_bool(out, *password);
            put_bool(out, *focused);
            put_u64(out, *caret as u64);
        }
        FormControlKind::Checkbox { checked } => {
            put_u8(out, 2);
            put_bool(out, *checked);
        }
        FormControlKind::Radio { checked } => {
            put_u8(out, 3);
            put_bool(out, *checked);
        }
        FormControlKind::Select { selected_label } => {
            put_u8(out, 4);
            put_str(out, selected_label);
        }
        FormControlKind::Range { value, focused, active } => {
            put_u8(out, 5);
            put_f32(out, *value);
            put_bool(out, *focused);
            put_bool(out, *active);
        }
    }
}

fn put_svg_ref(out: &mut Vec<u8>, bbox: makepad_web_types::Rect, svg: SvgHandle, id: &str) {
    put_rect(out, bbox);
    put_u64(out, svg.0);
    put_str(out, id);
}

fn put_item(out: &mut Vec<u8>, item: &DisplayItem) {
    match item {
        DisplayItem::PushClip { rect, radii } => {
            put_u8(out, 0);
            put_rect(out, *rect);
            put_radii(out, *radii);
        }
        DisplayItem::PopClip => put_u8(out, 1),
        DisplayItem::PushOpacity(opacity) => {
            put_u8(out, 2);
            put_f32(out, *opacity);
        }
        DisplayItem::PopOpacity => put_u8(out, 3),
        DisplayItem::PushTransform(m) => {
            put_u8(out, 4);
            for v in m {
                put_f32(out, *v);
            }
        }
        DisplayItem::PopTransform => put_u8(out, 5),
        DisplayItem::PushTransform3D { matrix, backface_hidden } => {
            put_u8(out, 32);
            matrix.iter().for_each(|v| put_f32(out, *v));
            put_bool(out, *backface_hidden);
        }
        DisplayItem::PopTransform3D => put_u8(out, 33),
        DisplayItem::PushScene3D => put_u8(out, 34),
        DisplayItem::BeginPlane3D { matrix, bounds, backface_hidden } => {
            put_u8(out, 35);
            matrix.iter().for_each(|v| put_f32(out, *v));
            put_rect(out, *bounds);
            put_bool(out, *backface_hidden);
        }
        DisplayItem::EndPlane3D => put_u8(out, 36),
        DisplayItem::PopScene3D => put_u8(out, 37),
        DisplayItem::SetImageRendering { pixelated } => {
            put_u8(out, 38);
            put_bool(out, *pixelated);
        }
        DisplayItem::PushScroll { id, offset } => {
            put_u8(out, 6);
            put_u64(out, id.0);
            put_point(out, *offset);
        }
        DisplayItem::PopScroll => put_u8(out, 7),
        DisplayItem::FillRect { rect, color, radii } => {
            put_u8(out, 8);
            put_rect(out, *rect);
            put_color(out, *color);
            put_radii(out, *radii);
        }
        DisplayItem::FillGradient { rect, radii, tile, pitch, fill } => {
            put_u8(out, 9);
            put_rect(out, *rect);
            put_radii(out, *radii);
            put_rect(out, *tile);
            put_size(out, *pitch);
            put_gradient(out, fill);
        }
        DisplayItem::FillImage { rect, radii, tile, pitch, picture } => {
            put_u8(out, 22);
            put_rect(out, *rect);
            put_radii(out, *radii);
            put_rect(out, *tile);
            put_size(out, *pitch);
            let (kind, handle) = match picture {
                PictureRef::Image(image) => (0, image.0),
                PictureRef::Svg(svg) => (1, svg.0),
            };
            put_u8(out, kind);
            put_u64(out, handle);
        }
        DisplayItem::PushClipShape(ClipShape::Ellipse { center, radii }) => {
            put_u8(out, 17);
            put_point(out, *center);
            put_size(out, *radii);
        }
        DisplayItem::PushClipShape(ClipShape::Polygon { points, even_odd }) => {
            put_u8(out, 18);
            put_bool(out, *even_odd);
            put_len(out, points.len());
            for p in points {
                put_point(out, *p);
            }
        }
        DisplayItem::PushFilter { bounds, ops } => {
            put_u8(out, 19);
            put_rect(out, *bounds);
            put_filter_ops(out, ops);
        }
        DisplayItem::PopFilter => put_u8(out, 20),
        DisplayItem::PushSvgFilter { bounds, bbox, svg, filter, current_color } => {
            put_u8(out, 29);
            put_rect(out, *bounds);
            put_svg_ref(out, *bbox, *svg, filter);
            put_color(out, *current_color);
        }
        DisplayItem::PushSvgClipPath { bbox, svg, clip_id } => {
            put_u8(out, 30);
            put_svg_ref(out, *bbox, *svg, clip_id);
        }
        DisplayItem::PushSvgMask { bounds, bbox, svg, mask_id, luminance } => {
            put_u8(out, 31);
            put_rect(out, *bounds);
            put_svg_ref(out, *bbox, *svg, mask_id);
            put_u8(out, luminance.map_or(2, u8::from));
        }
        DisplayItem::PushMask { bounds } => {
            put_u8(out, 23);
            put_rect(out, *bounds);
        }
        DisplayItem::MaskSource { luminance } => {
            put_u8(out, 24);
            put_bool(out, *luminance);
        }
        DisplayItem::PopMask => put_u8(out, 25),
        DisplayItem::PushGroup { blend, isolate } => {
            put_u8(out, 26);
            put_u8(out, *blend as u8);
            put_bool(out, *isolate);
        }
        DisplayItem::PopGroup => put_u8(out, 27),
        DisplayItem::BackdropFilter { rect, radii, ops } => {
            put_u8(out, 21);
            put_rect(out, *rect);
            put_radii(out, *radii);
            put_filter_ops(out, ops);
        }
        DisplayItem::BoxShadow { rect, offset, blur, spread, color, radii, inset } => {
            put_u8(out, 10);
            put_rect(out, *rect);
            put_point(out, *offset);
            put_f32(out, *blur);
            put_f32(out, *spread);
            put_color(out, *color);
            put_radii(out, *radii);
            put_bool(out, *inset);
        }
        DisplayItem::Border { rect, widths, colors, styles, radii } => {
            put_u8(out, 11);
            put_rect(out, *rect);
            put_edges(out, *widths);
            for color in colors {
                put_color(out, *color);
            }
            for style in styles {
                put_border_style(out, *style);
            }
            put_radii(out, *radii);
        }
        DisplayItem::TextRun { pos, max_width, text, font, color, decoration } => {
            put_u8(out, 12);
            put_point(out, *pos);
            put_f32(out, *max_width);
            put_str(out, text);
            put_font(out, font);
            put_color(out, *color);
            put_decoration(out, *decoration);
        }
        DisplayItem::DrawImage { rect, image } => {
            put_u8(out, 13);
            put_rect(out, *rect);
            put_u64(out, image.0);
        }
        DisplayItem::DrawSvg { rect, svg } => {
            put_u8(out, 14);
            put_rect(out, *rect);
            put_u64(out, svg.0);
        }
        DisplayItem::DrawCanvas { rect, canvas } => {
            put_u8(out, 15);
            put_rect(out, *rect);
            put_u64(out, canvas.0);
        }
        DisplayItem::DrawVideo { rect, video } => {
            put_u8(out, 28);
            put_rect(out, *rect);
            put_u64(out, video.0);
        }
        DisplayItem::FormControl { rect, kind, font_size, disabled, face, accent, ink } => {
            put_u8(out, 16);
            put_rect(out, *rect);
            put_form_control(out, kind);
            put_f32(out, *font_size);
            put_bool(out, *disabled);
            put_bool(out, *face);
            put_bool(out, accent.is_some());
            put_color(out, accent.unwrap_or_default());
            put_color(out, *ink);
        }
    }
}

pub(crate) fn put_display_list(out: &mut Vec<u8>, list: &DisplayList) {
    out.reserve(24 + list.items.len().saturating_mul(32));
    put_size(out, list.viewport);
    put_size(out, list.content_size);
    put_color(out, list.background);
    put_len(out, list.items.len());
    for item in &list.items {
        put_item(out, item);
    }
}

impl Reader<'_> {
    fn border_style(&mut self) -> Result<BorderStyle, IpcError> {
        Ok(match self.u8()? {
            0 => BorderStyle::None,
            1 => BorderStyle::Hidden,
            2 => BorderStyle::Solid,
            3 => BorderStyle::Dashed,
            4 => BorderStyle::Dotted,
            5 => BorderStyle::Double,
            tag => return Err(IpcError::InvalidTag { what: "BorderStyle", tag }),
        })
    }

    fn opt_f32(&mut self) -> Result<Option<f32>, IpcError> {
        let (some, v) = (self.bool()?, self.f32()?);
        Ok(some.then_some(v))
    }

    fn decoration(&mut self) -> Result<TextDecoration, IpcError> {
        Ok(TextDecoration {
            underline: self.bool()?,
            overline: self.bool()?,
            line_through: self.bool()?,
            color: self.color()?,
            style: match self.u8()? {
                0 => DecorationStyle::Solid,
                1 => DecorationStyle::Double,
                2 => DecorationStyle::Dotted,
                3 => DecorationStyle::Dashed,
                4 => DecorationStyle::Wavy,
                tag => return Err(IpcError::InvalidTag { what: "DecorationStyle", tag }),
            },
            thickness: self.opt_f32()?,
            underline_offset: self.opt_f32()?,
        })
    }

    fn gradient(&mut self) -> Result<GradientFill, IpcError> {
        let kind = match self.u8()? {
            0 => GradientKind::Linear { angle_deg: self.f32()? },
            1 => GradientKind::Radial { center: self.point()?, radii: self.size()? },
            2 => GradientKind::Conic { center: self.point()?, from_deg: self.f32()? },
            tag => return Err(IpcError::InvalidTag { what: "GradientKind", tag }),
        };
        // A stop is its offset and its colour: 8 bytes.
        let (count, mut stops) = self.list_header("gradient stops", 8)?;
        for _ in 0..count {
            stops.push(GradientStop { offset: self.f32()?, color: self.color()? });
        }
        Ok(GradientFill { kind, stops, repeating: self.bool()? })
    }

    fn filter_ops(&mut self) -> Result<Vec<FilterOp>, IpcError> {
        // The smallest op is a blur: its tag and one f32.
        let (count, mut ops) = self.list_header("filter ops", 5)?;
        for _ in 0..count {
            ops.push(match self.u8()? {
                0 => FilterOp::Blur(self.f32()?),
                1 => {
                    let mut m = [0.0f32; 20];
                    for v in &mut m {
                        *v = self.f32()?;
                    }
                    FilterOp::ColorMatrix(m)
                }
                2 => FilterOp::DropShadow { offset: self.point()?, blur: self.f32()?, color: self.color()? },
                tag => return Err(IpcError::InvalidTag { what: "FilterOp", tag }),
            });
        }
        Ok(ops)
    }
}

fn get_form_control(r: &mut Reader) -> Result<FormControlKind, IpcError> {
    Ok(match r.u8()? {
        0 => FormControlKind::Button { label: r.string()?, pressed: r.bool()? },
        1 => FormControlKind::TextInput {
            value: r.string()?,
            placeholder: r.string()?,
            password: r.bool()?,
            focused: r.bool()?,
            caret: {
                let caret = r.u64()?;
                usize::try_from(caret)
                    .map_err(|_| IpcError::LengthOverflow { what: "caret", count: caret })?
            },
        },
        2 => FormControlKind::Checkbox { checked: r.bool()? },
        3 => FormControlKind::Radio { checked: r.bool()? },
        4 => FormControlKind::Select { selected_label: r.string()? },
        5 => FormControlKind::Range { value: r.f32()?, focused: r.bool()?, active: r.bool()? },
        tag => return Err(IpcError::InvalidTag { what: "FormControlKind", tag }),
    })
}

fn get_item(r: &mut Reader) -> Result<DisplayItem, IpcError> {
    Ok(match r.u8()? {
        0 => DisplayItem::PushClip { rect: r.rect()?, radii: r.radii()? },
        1 => DisplayItem::PopClip,
        2 => DisplayItem::PushOpacity(r.f32()?),
        3 => DisplayItem::PopOpacity,
        4 => {
            let mut m = [0.0f32; 6];
            for v in &mut m {
                *v = r.f32()?;
            }
            DisplayItem::PushTransform(m)
        }
        5 => DisplayItem::PopTransform,
        32 => {
            let mut matrix = [0.0f32; 16];
            for v in &mut matrix {
                *v = r.f32()?;
            }
            DisplayItem::PushTransform3D { matrix, backface_hidden: r.bool()? }
        }
        33 => DisplayItem::PopTransform3D,
        34 => DisplayItem::PushScene3D,
        35 => {
            let mut matrix = [0.0f32; 16];
            for v in &mut matrix {
                *v = r.f32()?;
            }
            DisplayItem::BeginPlane3D { matrix, bounds: r.rect()?, backface_hidden: r.bool()? }
        }
        36 => DisplayItem::EndPlane3D,
        37 => DisplayItem::PopScene3D,
        38 => DisplayItem::SetImageRendering { pixelated: r.bool()? },
        6 => DisplayItem::PushScroll { id: ScrollId(r.u64()?), offset: r.point()? },
        7 => DisplayItem::PopScroll,
        8 => DisplayItem::FillRect { rect: r.rect()?, color: r.color()?, radii: r.radii()? },
        9 => DisplayItem::FillGradient {
            rect: r.rect()?,
            radii: r.radii()?,
            tile: r.rect()?,
            pitch: r.size()?,
            fill: r.gradient()?,
        },
        10 => DisplayItem::BoxShadow {
            rect: r.rect()?,
            offset: r.point()?,
            blur: r.f32()?,
            spread: r.f32()?,
            color: r.color()?,
            radii: r.radii()?,
            inset: r.bool()?,
        },
        11 => DisplayItem::Border {
            rect: r.rect()?,
            widths: r.edges()?,
            colors: [r.color()?, r.color()?, r.color()?, r.color()?],
            styles: [r.border_style()?, r.border_style()?, r.border_style()?, r.border_style()?],
            radii: r.radii()?,
        },
        12 => DisplayItem::TextRun {
            pos: r.point()?,
            max_width: r.f32()?,
            text: r.string()?,
            font: r.font()?,
            color: r.color()?,
            decoration: r.decoration()?,
        },
        13 => DisplayItem::DrawImage { rect: r.rect()?, image: ImageHandle(r.u64()?) },
        14 => DisplayItem::DrawSvg { rect: r.rect()?, svg: SvgHandle(r.u64()?) },
        15 => DisplayItem::DrawCanvas { rect: r.rect()?, canvas: CanvasHandle(r.u64()?) },
        16 => DisplayItem::FormControl {
            rect: r.rect()?,
            kind: get_form_control(r)?,
            font_size: r.f32()?,
            disabled: r.bool()?,
            face: r.bool()?,
            accent: { let some = r.bool()?; let color = r.color()?; some.then_some(color) },
            ink: r.color()?,
        },
        17 => DisplayItem::PushClipShape(ClipShape::Ellipse { center: r.point()?, radii: r.size()? }),
        18 => {
            let even_odd = r.bool()?;
            // A point is two f32s.
            let (count, mut points) = r.list_header("polygon points", 8)?;
            for _ in 0..count {
                points.push(r.point()?);
            }
            DisplayItem::PushClipShape(ClipShape::Polygon { points, even_odd })
        }
        19 => DisplayItem::PushFilter { bounds: r.rect()?, ops: r.filter_ops()? },
        20 => DisplayItem::PopFilter,
        29 => DisplayItem::PushSvgFilter { bounds: r.rect()?, bbox: r.rect()?, svg: SvgHandle(r.u64()?), filter: r.string()?, current_color: r.color()? },
        30 => DisplayItem::PushSvgClipPath { bbox: r.rect()?, svg: SvgHandle(r.u64()?), clip_id: r.string()? },
        31 => DisplayItem::PushSvgMask { bounds: r.rect()?, bbox: r.rect()?, svg: SvgHandle(r.u64()?), mask_id: r.string()?,
            luminance: match r.u8()? { 2 => None, v => Some(v != 0) } },
        23 => DisplayItem::PushMask { bounds: r.rect()? },
        24 => DisplayItem::MaskSource { luminance: r.bool()? },
        25 => DisplayItem::PopMask,
        26 => {
            let tag = r.u8()?;
            let blend = *BlendMode::ALL.get(usize::from(tag)).ok_or(IpcError::InvalidTag { what: "BlendMode", tag })?;
            DisplayItem::PushGroup { blend, isolate: r.bool()? }
        }
        27 => DisplayItem::PopGroup,
        28 => DisplayItem::DrawVideo { rect: r.rect()?, video: VideoHandle(r.u64()?) },
        21 => DisplayItem::BackdropFilter { rect: r.rect()?, radii: r.radii()?, ops: r.filter_ops()? },
        22 => DisplayItem::FillImage {
            rect: r.rect()?,
            radii: r.radii()?,
            tile: r.rect()?,
            pitch: r.size()?,
            picture: match r.u8()? {
                0 => PictureRef::Image(ImageHandle(r.u64()?)),
                1 => PictureRef::Svg(SvgHandle(r.u64()?)),
                tag => return Err(IpcError::InvalidTag { what: "PictureRef", tag }),
            },
        },
        tag => return Err(IpcError::InvalidTag { what: "DisplayItem", tag }),
    })
}

pub(crate) fn get_display_list(r: &mut Reader) -> Result<DisplayList, IpcError> {
    let viewport = r.size()?;
    let content_size = r.size()?;
    let background = r.color()?;
    // The smallest item is its tag byte.
    let (count, mut items) = r.list_header("display items", 1)?;
    for _ in 0..count {
        items.push(get_item(r)?);
    }
    Ok(DisplayList { viewport, content_size, background, items })
}
