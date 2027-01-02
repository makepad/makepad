#![forbid(unsafe_code)]
//! Display-list and display-item wire encoding and decoding.

use crate::display_list::{
    CompositorAnimTrack, CompositorKeyframe, CompositorLayerProp as Prop, CompositorLayerSlot,
    CompositorValue as Value, ScrollLayer, TimelineBinding,
};
use crate::domain_ipc::{
    put_bool, put_color, put_edges, put_f32, put_font, put_len, put_point, put_radii, put_rect, put_size,
    put_str, put_u32, put_u64, put_u8, IpcError, Reader,
};
use crate::{
    BackdropFilterData, BlendMode, BorderData, BorderStyle, BoxShadowData, CanvasHandle, ClipShape, DecorationStyle,
    DisplayItem, DisplayList, FillGradientData, FillImageData, FilterOp, FontSpec, FontTableId, FormControlData,
    FormControlKind, GradientFill, GradientKind, GradientStop, ImageHandle, PictureRef, Plane3DData, PushFilterData,
    ScrollId, ScrollTrack, Scrollbars, SvgClipPathData, SvgFilterData, SvgHandle, SvgMaskData, TextDecoration, TextSpan, Transform3DData,
    VideoHandle,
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

fn put_svg_ref(out: &mut Vec<u8>, bbox: crate::Rect, svg: SvgHandle, id: &str) {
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
        DisplayItem::PushTransform3D(t) => {
            put_u8(out, 32);
            t.matrix.iter().for_each(|v| put_f32(out, *v));
            put_bool(out, t.backface_hidden);
        }
        DisplayItem::PopTransform3D => put_u8(out, 33),
        DisplayItem::PushScene3D => put_u8(out, 34),
        DisplayItem::BeginPlane3D(plane) => {
            put_u8(out, 35);
            plane.matrix.iter().for_each(|v| put_f32(out, *v));
            put_rect(out, plane.bounds);
            put_bool(out, plane.backface_hidden);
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
        DisplayItem::FillGradient(g) => {
            put_u8(out, 9);
            put_rect(out, g.rect);
            put_radii(out, g.radii);
            put_rect(out, g.tile);
            put_size(out, g.pitch);
            put_gradient(out, &g.fill);
        }
        DisplayItem::FillImage(f) => {
            put_u8(out, 22);
            put_rect(out, f.rect);
            put_radii(out, f.radii);
            put_rect(out, f.tile);
            put_size(out, f.pitch);
            let (kind, handle) = match f.picture {
                PictureRef::Image(image) => (0, image.0),
                PictureRef::Svg(svg) => (1, svg.0),
            };
            put_u8(out, kind);
            put_u64(out, handle);
        }
        DisplayItem::PushClipShape(shape) => match &**shape {
            ClipShape::Ellipse { center, radii } => {
                put_u8(out, 17);
                put_point(out, *center);
                put_size(out, *radii);
            }
            ClipShape::Polygon { points, even_odd } => {
                put_u8(out, 18);
                put_bool(out, *even_odd);
                put_len(out, points.len());
                for p in points {
                    put_point(out, *p);
                }
            }
        },
        DisplayItem::PushFilter(f) => {
            put_u8(out, 19);
            put_rect(out, f.bounds);
            put_filter_ops(out, &f.ops);
        }
        DisplayItem::PopFilter => put_u8(out, 20),
        DisplayItem::PushSvgFilter(f) => {
            put_u8(out, 29);
            put_rect(out, f.bounds);
            put_svg_ref(out, f.bbox, f.svg, &f.filter);
            put_color(out, f.current_color);
        }
        DisplayItem::PushSvgClipPath(c) => {
            put_u8(out, 30);
            put_svg_ref(out, c.bbox, c.svg, &c.clip_id);
        }
        DisplayItem::PushSvgMask(m) => {
            put_u8(out, 31);
            put_rect(out, m.bounds);
            put_svg_ref(out, m.bbox, m.svg, &m.mask_id);
            put_u8(out, m.luminance.map_or(2, u8::from));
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
        DisplayItem::BackdropFilter(b) => {
            put_u8(out, 21);
            put_rect(out, b.rect);
            put_radii(out, b.radii);
            put_filter_ops(out, &b.ops);
        }
        DisplayItem::BoxShadow(s) => {
            put_u8(out, 10);
            put_rect(out, s.rect);
            put_point(out, s.offset);
            put_f32(out, s.blur);
            put_f32(out, s.spread);
            put_color(out, s.color);
            put_radii(out, s.radii);
            put_bool(out, s.inset);
        }
        DisplayItem::Border(b) => {
            put_u8(out, 11);
            put_rect(out, b.rect);
            put_edges(out, b.widths);
            for color in b.colors {
                put_color(out, color);
            }
            for style in b.styles {
                put_border_style(out, style);
            }
            put_radii(out, b.radii);
        }
        // The text and the font live once in the list's tables; a run names them by index.
        DisplayItem::TextRun { pos, max_width, span, font_id, color, decoration } => {
            put_u8(out, 12);
            put_point(out, *pos);
            put_f32(out, *max_width);
            put_u32(out, span.start);
            put_u32(out, span.len);
            put_u32(out, font_id.0);
            put_color(out, *color);
            put_bool(out, decoration.is_some());
            if let Some(decoration) = decoration {
                put_decoration(out, **decoration);
            }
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
        DisplayItem::SurfaceHitRegion { surface_id, rect, radii } => {
            put_u8(out, 40);
            put_u64(out, surface_id.0);
            put_rect(out, *rect);
            put_radii(out, *radii);
        }
        DisplayItem::EmbedSurface { surface_id, rect, clip_radii } => {
            put_u8(out, 39);
            put_u64(out, surface_id.0);
            put_rect(out, *rect);
            put_radii(out, *clip_radii);
        }
        DisplayItem::DrawVideo { rect, video } => {
            put_u8(out, 28);
            put_rect(out, *rect);
            put_u64(out, video.0);
        }
        DisplayItem::FormControl(c) => {
            put_u8(out, 16);
            put_rect(out, c.rect);
            put_form_control(out, &c.kind);
            put_f32(out, c.font_size);
            put_bool(out, c.disabled);
            put_bool(out, c.face);
            put_bool(out, c.accent.is_some());
            put_color(out, c.accent.unwrap_or_default());
            put_color(out, c.ink);
        }
    }
}

fn put_scrollbars(out: &mut Vec<u8>, bars: &Scrollbars) {
    for track in bars.tracks {
        put_u8(out, match track { ScrollTrack::Auto => 0, ScrollTrack::Always => 1, ScrollTrack::Never => 2 });
    }
    put_f32(out, bars.thickness);
    put_bool(out, bars.colors.is_some());
    for color in bars.colors.into_iter().flatten() { put_color(out, color); }
    put_bool(out, bars.left);
    put_size(out, bars.gutters);
    for reversed in bars.reversed { put_bool(out, reversed); }
}

fn get_scrollbars(r: &mut Reader) -> Result<Scrollbars, IpcError> {
    let mut track = || Ok(match r.u8()? {
        0 => ScrollTrack::Auto,
        1 => ScrollTrack::Always,
        2 => ScrollTrack::Never,
        tag => return Err(IpcError::InvalidTag { what: "scroll track", tag }),
    });
    let tracks = [track()?, track()?];
    let bars = Scrollbars { tracks, thickness: r.f32()?, colors: if r.bool()? { Some([r.color()?, r.color()?]) } else { None },
        left: r.bool()?, gutters: r.size()?, reversed: [r.bool()?, r.bool()?] };
    if !bars.is_valid() { return Err(IpcError::InvalidTag { what: "scrollbar geometry", tag: 0 }); }
    Ok(bars)
}

/// Header, then the font table, then the text arena, then the items: a text run carries only
/// indices into the two tables, so each string and each font crosses the wire once per frame.
pub(crate) fn put_display_list(out: &mut Vec<u8>, list: &DisplayList) {
    out.reserve(32 + list.text_arena.len() + list.items.len().saturating_mul(32));
    put_size(out, list.viewport);
    put_size(out, list.content_size);
    put_color(out, list.background);
    put_scrollbars(out, &list.scrollbars);
    put_len(out, list.fonts.len());
    for font in &list.fonts {
        put_font(out, font);
    }
    put_str(out, &list.text_arena);
    put_len(out, list.layer_slots.len());
    for slot in &list.layer_slots {
        put_u32(out, slot.node);
        put_len(out, slot.item);
        match slot.property {
            Prop::Transform => put_u8(out, 0),
            Prop::Opacity => put_u8(out, 1),
            Prop::ClipPath => put_u8(out, 2),
            Prop::Filter => put_u8(out, 3),
            Prop::Fixed => put_u8(out, 4),
            Prop::Sticky => put_u8(out, 5),
            Prop::Surface => put_u8(out, 6),
            Prop::Effect => put_u8(out, 7),
            Prop::Scroll(port) => {
                put_u8(out, 8);
                for p in [port.min, port.max, port.covered_min, port.covered_max] { put_point(out, p); }
                for b in port.chain { put_bool(out, b); }
            }
        }
    }
    put_len(out, list.compositor_anims.len());
    for track in &list.compositor_anims {
        put_u64(out, track.id);
        put_u32(out, track.node);
        match track.timeline {
            TimelineBinding::DocumentTime => put_u8(out, 0),
            TimelineBinding::ScrollTimeline { scroller_node, horizontal, start_px, end_px }
            | TimelineBinding::ViewTimeline { scroller_node, horizontal, start_px, end_px } => {
                put_u8(out, if matches!(track.timeline, TimelineBinding::ScrollTimeline { .. }) { 1 } else { 2 });
                put_u32(out, scroller_node);
                put_bool(out, horizontal);
                put_f32(out, start_px);
                put_f32(out, end_px);
            }
        }
        for ms in [track.elapsed_ms, track.duration_ms, track.playback_rate] { put_u64(out, ms.to_bits()); }
        put_opt_f32(out, track.iterations);
        put_bool(out, track.reverse);
        put_bool(out, track.alternate);
        for x in track.easing { put_f32(out, x); }
        put_len(out, track.keyframes.len());
        for key in &track.keyframes {
            put_f32(out, key.offset);
            for x in key.easing { put_f32(out, x); }
            match key.value {
                Value::Transform(m) => { put_u8(out, 0); for x in m { put_f32(out, x); } }
                Value::Opacity(a) => { put_u8(out, 1); put_f32(out, a); }
                Value::ClipPath(r, radii) => { put_u8(out, 2); put_rect(out, r); put_radii(out, radii); }
                Value::Filter(op) => { put_u8(out, 3); put_filter_ops(out, &[op]); }
            }
        }
    }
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

/// A text run's indices are checked against the frame's own tables here, so a decoded list never
/// names a font it lacks or a span outside its arena or inside a UTF-8 sequence.
fn get_text_run(r: &mut Reader, fonts: &[FontSpec], arena: &str) -> Result<DisplayItem, IpcError> {
    let (pos, max_width) = (r.point()?, r.f32()?);
    let (start, len, font) = (r.u32()?, r.u32()?, r.u32()?);
    let in_arena = start
        .checked_add(len)
        .and_then(|end| arena.get(start as usize..end as usize))
        .is_some();
    if !in_arena {
        return Err(IpcError::InvalidTextSpan { start, len });
    }
    if font as usize >= fonts.len() {
        return Err(IpcError::InvalidFontId(font));
    }
    let color = r.color()?;
    let decoration = if r.bool()? { Some(Box::new(r.decoration()?)) } else { None };
    Ok(DisplayItem::TextRun { pos, max_width, span: TextSpan { start, len }, font_id: FontTableId(font), color, decoration })
}

fn get_item(r: &mut Reader, fonts: &[FontSpec], arena: &str) -> Result<DisplayItem, IpcError> {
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
            DisplayItem::from(Transform3DData { matrix, backface_hidden: r.bool()? })
        }
        33 => DisplayItem::PopTransform3D,
        34 => DisplayItem::PushScene3D,
        35 => {
            let mut matrix = [0.0f32; 16];
            for v in &mut matrix {
                *v = r.f32()?;
            }
            DisplayItem::from(Plane3DData { matrix, bounds: r.rect()?, backface_hidden: r.bool()? })
        }
        36 => DisplayItem::EndPlane3D,
        37 => DisplayItem::PopScene3D,
        38 => DisplayItem::SetImageRendering { pixelated: r.bool()? },
        6 => DisplayItem::PushScroll { id: ScrollId(r.u64()?), offset: r.point()? },
        7 => DisplayItem::PopScroll,
        8 => DisplayItem::FillRect { rect: r.rect()?, color: r.color()?, radii: r.radii()? },
        9 => DisplayItem::from(FillGradientData {
            rect: r.rect()?,
            radii: r.radii()?,
            tile: r.rect()?,
            pitch: r.size()?,
            fill: r.gradient()?,
        }),
        10 => DisplayItem::from(BoxShadowData {
            rect: r.rect()?,
            offset: r.point()?,
            blur: r.f32()?,
            spread: r.f32()?,
            color: r.color()?,
            radii: r.radii()?,
            inset: r.bool()?,
        }),
        11 => DisplayItem::from(BorderData {
            rect: r.rect()?,
            widths: r.edges()?,
            colors: [r.color()?, r.color()?, r.color()?, r.color()?],
            styles: [r.border_style()?, r.border_style()?, r.border_style()?, r.border_style()?],
            radii: r.radii()?,
        }),
        12 => get_text_run(r, fonts, arena)?,
        13 => DisplayItem::DrawImage { rect: r.rect()?, image: ImageHandle(r.u64()?) },
        14 => DisplayItem::DrawSvg { rect: r.rect()?, svg: SvgHandle(r.u64()?) },
        15 => DisplayItem::DrawCanvas { rect: r.rect()?, canvas: CanvasHandle(r.u64()?) },
        16 => DisplayItem::from(FormControlData {
            rect: r.rect()?,
            kind: get_form_control(r)?,
            font_size: r.f32()?,
            disabled: r.bool()?,
            face: r.bool()?,
            accent: { let some = r.bool()?; let color = r.color()?; some.then_some(color) },
            ink: r.color()?,
        }),
        17 => DisplayItem::push_clip_shape(ClipShape::Ellipse { center: r.point()?, radii: r.size()? }),
        18 => {
            let even_odd = r.bool()?;
            // A point is two f32s.
            let (count, mut points) = r.list_header("polygon points", 8)?;
            for _ in 0..count {
                points.push(r.point()?);
            }
            DisplayItem::push_clip_shape(ClipShape::Polygon { points, even_odd })
        }
        19 => DisplayItem::from(PushFilterData { bounds: r.rect()?, ops: r.filter_ops()? }),
        20 => DisplayItem::PopFilter,
        29 => DisplayItem::from(SvgFilterData { bounds: r.rect()?, bbox: r.rect()?, svg: SvgHandle(r.u64()?), filter: r.string()?, current_color: r.color()? }),
        30 => DisplayItem::from(SvgClipPathData { bbox: r.rect()?, svg: SvgHandle(r.u64()?), clip_id: r.string()? }),
        31 => DisplayItem::from(SvgMaskData { bounds: r.rect()?, bbox: r.rect()?, svg: SvgHandle(r.u64()?), mask_id: r.string()?,
            luminance: match r.u8()? {
                0 => Some(false),
                1 => Some(true),
                2 => None,
                tag => return Err(IpcError::InvalidTag { what: "MaskLuminance", tag }),
            } }),
        23 => DisplayItem::PushMask { bounds: r.rect()? },
        24 => DisplayItem::MaskSource { luminance: r.bool()? },
        25 => DisplayItem::PopMask,
        26 => {
            let tag = r.u8()?;
            let blend = *BlendMode::ALL.get(usize::from(tag)).ok_or(IpcError::InvalidTag { what: "BlendMode", tag })?;
            DisplayItem::PushGroup { blend, isolate: r.bool()? }
        }
        27 => DisplayItem::PopGroup,
        40 => DisplayItem::SurfaceHitRegion { surface_id: crate::SurfaceId(r.u64()?), rect: r.rect()?, radii: r.radii()? },
        39 => DisplayItem::EmbedSurface { surface_id: crate::SurfaceId(r.u64()?), rect: r.rect()?, clip_radii: r.radii()? },
        28 => DisplayItem::DrawVideo { rect: r.rect()?, video: VideoHandle(r.u64()?) },
        21 => DisplayItem::from(BackdropFilterData { rect: r.rect()?, radii: r.radii()?, ops: r.filter_ops()? }),
        22 => DisplayItem::from(FillImageData {
            rect: r.rect()?,
            radii: r.radii()?,
            tile: r.rect()?,
            pitch: r.size()?,
            picture: match r.u8()? {
                0 => PictureRef::Image(ImageHandle(r.u64()?)),
                1 => PictureRef::Svg(SvgHandle(r.u64()?)),
                tag => return Err(IpcError::InvalidTag { what: "PictureRef", tag }),
            },
        }),
        tag => return Err(IpcError::InvalidTag { what: "DisplayItem", tag }),
    })
}

pub(crate) fn get_display_list(r: &mut Reader) -> Result<DisplayList, IpcError> {
    let viewport = r.size()?;
    let content_size = r.size()?;
    let background = r.color()?;
    let scrollbars = get_scrollbars(r)?;
    // The smallest font is a family count, size, weight, italic flag and two spacings: 19 bytes.
    let (font_count, mut fonts) = r.list_header("fonts", 19)?;
    for _ in 0..font_count {
        fonts.push(r.font()?);
    }
    // The arena's length is a u32 on the wire, so a decoded arena never outgrows a `TextSpan`.
    let text_arena = r.string()?;
    let (n, mut layer_slots) = r.list_header("layer slots", 9)?;
    for _ in 0..n {
        let node = r.u32()?;
        let item = r.u32()? as usize;
        let property = match r.u8()? {
            0 => Prop::Transform,
            1 => Prop::Opacity,
            2 => Prop::ClipPath,
            3 => Prop::Filter,
            4 => Prop::Fixed,
            5 => Prop::Sticky,
            6 => Prop::Surface,
            7 => Prop::Effect,
            8 => {
                let port = ScrollLayer { min: r.point()?, max: r.point()?, covered_min: r.point()?,
                    covered_max: r.point()?, chain: [r.bool()?, r.bool()?] };
                let ordered = |a: f32, b: f32, c: f32, d: f32| a.is_finite() && d.is_finite() && a <= b && b <= c && c <= d;
                if !ordered(port.min.x, port.covered_min.x, port.covered_max.x, port.max.x)
                    || !ordered(port.min.y, port.covered_min.y, port.covered_max.y, port.max.y) {
                    return Err(IpcError::InvalidTag { what: "scroll bounds", tag: 8 });
                }
                Prop::Scroll(port)
            }
            tag => return Err(IpcError::InvalidTag { what: "layer property", tag }),
        };
        layer_slots.push(CompositorLayerSlot { node, item, property });
    }
    let (n, mut compositor_anims) = r.list_header("compositor animations", 64)?;
    for _ in 0..n { compositor_anims.push(get_track(r)?); }
    // The smallest item is its tag byte.
    let (count, mut items) = r.list_header("display items", 1)?;
    for _ in 0..count {
        items.push(get_item(r, &fonts, &text_arena)?);
    }
    if layer_slots.iter().any(|slot| slot.item >= count) {
        return Err(IpcError::InvalidTag { what: "layer item", tag: 0 });
    }
    Ok(DisplayList { viewport, content_size, background, scrollbars, items, fonts, text_arena, layer_slots, compositor_anims })
}

fn get_track(r: &mut Reader) -> Result<CompositorAnimTrack, IpcError> {
    let bad = || IpcError::InvalidTag { what: "animation track", tag: 0 };
    let curve = |r: &mut Reader| {
        let c = [r.f32()?, r.f32()?, r.f32()?, r.f32()?];
        if !(0.0..=1.0).contains(&c[0]) || !(0.0..=1.0).contains(&c[2])
            || !c[1].is_finite() || !c[3].is_finite() { return Err(bad()); }
        Ok(c)
    };
    let id = r.u64()?;
    let node = r.u32()?;
    let timeline = match r.u8()? {
        0 => TimelineBinding::DocumentTime,
        tag @ (1 | 2) => {
            let (scroller_node, horizontal, start_px, end_px) = (r.u32()?, r.bool()?, r.f32()?, r.f32()?);
            if !(end_px - start_px).is_finite() || start_px == end_px { return Err(bad()); }
            if tag == 1 { TimelineBinding::ScrollTimeline { scroller_node, horizontal, start_px, end_px } }
            else { TimelineBinding::ViewTimeline { scroller_node, horizontal, start_px, end_px } }
        }
        tag => return Err(IpcError::InvalidTag { what: "animation timeline", tag }),
    };
    let elapsed_ms = f64::from_bits(r.u64()?);
    let duration_ms = f64::from_bits(r.u64()?);
    let playback_rate = f64::from_bits(r.u64()?);
    let iterations = r.opt_f32()?;
    if !elapsed_ms.is_finite() || !duration_ms.is_finite() || duration_ms <= 0. || !playback_rate.is_finite()
        || iterations.is_some_and(|x| !x.is_finite() || x <= 0.) { return Err(bad()); }
    let (reverse, alternate, easing) = (r.bool()?, r.bool()?, curve(r)?);
    let (n, mut keyframes) = r.list_header::<CompositorKeyframe>("animation keyframes", 25)?;
    if n < 2 { return Err(bad()); }
    for _ in 0..n {
        let offset = r.f32()?;
        let easing = curve(r)?;
        let value = match r.u8()? {
            0 => {
                let mut m = [0.; 6];
                for v in &mut m { *v = r.f32()?; if !v.is_finite() { return Err(bad()); } }
                Value::Transform(m)
            }
            1 => {
                let a = r.f32()?;
                if !(0.0..=1.0).contains(&a) { return Err(bad()); }
                Value::Opacity(a)
            }
            2 => {
                let (p, b) = (r.rect()?, r.radii()?);
                if ![p.x, p.y, p.width, p.height, b.tl, b.tr, b.bl, b.br].into_iter().all(f32::is_finite) { return Err(bad()); }
                Value::ClipPath(p, b)
            }
            3 => {
                let ops = r.filter_ops()?;
                match ops.as_slice() {
                    [op @ FilterOp::Blur(x)] if x.is_finite() && *x >= 0. => Value::Filter(*op),
                    [op @ FilterOp::ColorMatrix(m)] if m.iter().all(|v| v.is_finite()) => Value::Filter(*op),
                    [op @ FilterOp::DropShadow { offset, blur, .. }] if offset.x.is_finite() && offset.y.is_finite()
                        && blur.is_finite() && *blur >= 0. => Value::Filter(*op),
                    _ => return Err(bad()),
                }
            }
            tag => return Err(IpcError::InvalidTag { what: "animation value", tag }),
        };
        if !(0.0..=1.0).contains(&offset) || keyframes.last().is_some_and(|k| k.offset > offset
            || std::mem::discriminant(&k.value) != std::mem::discriminant(&value)) { return Err(bad()); }
        keyframes.push(CompositorKeyframe { offset, easing, value });
    }
    Ok(CompositorAnimTrack { id, node, timeline, elapsed_ms, duration_ms, playback_rate, iterations,
        reverse, alternate, easing, keyframes })
}
