#![forbid(unsafe_code)]
//! The replaced half of `Builder::element`: what an `<svg>`, `<img>`, `<object>`, `<embed>`,
//! `<video>`, `<canvas>`, form control or `<iframe>` shows in place of its contents, and the
//! used-style adjustments its picture's intrinsic dimensions ask for once the box is styled.

use super::*;

/// What the replaced switch learned that the used style adjusts afterwards.
pub(super) struct ReplacedFixups {
    svg_intr: Option<crate::svg_embed::SvgIntrinsic>,
    inline_svg_vb_only: Option<(f32, f32)>,
    textarea: Option<TextareaFix>,
}

/// Gives layout the view size and paint the original picture size. On the cloned used style,
/// the four resolved pixel insets are followed by the natural width and height in pixels.
pub(super) fn apply_used_view_box(bs: &mut makepad_web_css::BoxStyle, replacement: &mut Replacement) {
    use makepad_web_css::PropId::ObjectViewBox;
    // An SVG's default object size is not a natural size.
    let natural = replacement.intrinsic_size.filter(|&size| match replacement.content {
        Some(PaintContent::Image(_) | PaintContent::Canvas(_) | PaintContent::Video(_)) => true,
        Some(PaintContent::Svg(_)) => size != Size::new(300.0, 150.0),
        _ => false,
    });
    let Some(view) = build_images::apply_view_box(bs, natural) else { return };
    let Some(natural) = natural.filter(|n| {
        n.width.is_finite() && n.height.is_finite() && view.width.is_finite() && view.height.is_finite()
    }) else {
        if let Some(ext) = bs.ext.as_mut() {
            ext.set_extra(ObjectViewBox, None);
        }
        return;
    };
    if let Some(ext) = bs.ext.as_mut() {
        if let Some(prefix) = ext.extra(ObjectViewBox).and_then(|s| s.strip_suffix(')')) {
            let encoded = format!("{prefix} {}px {}px)", natural.width, natural.height);
            ext.set_extra(ObjectViewBox, Some(encoded));
            replacement.intrinsic_size = Some(view);
            if let Some(dims) = &mut replacement.natural {
                dims.width = Some(view.width);
                dims.height = Some(view.height);
                dims.ratio = (view.width > 0.0 && view.height > 0.0).then(|| view.width / view.height);
            }
        }
    }
}

/// What a `<textarea>` asks of its used style.
pub(super) struct TextareaFix {
    /// Its `cols` × `rows` content size, physical.
    pub size: Size,
    /// Its value is being edited, so `text-overflow` clips (CSS Overflow 4 §5.1 lets the UA;
    /// engines do so for a `<textarea>`).
    pub focused: bool,
    /// In block flow an `auto` width fits the control rather than filling the line, as a form
    /// control's does; a flex or grid item, or a box with both insets, still stretches.
    pub fit_width: bool,
}

/// What a `<textarea>`'s placeholder looks like (the UA's `::placeholder` colour).
const PLACEHOLDER: makepad_web_types::Color = makepad_web_types::Color::rgb(0x75, 0x75, 0x75);

impl Builder<'_> {
    /// An `inside` list item's marker picture as the inline replaced box that starts its
    /// contents (CSS Lists 3 §3.2), in place of its marker; `None` (the marker stays) when the
    /// item has no such picture or it has not loaded. `own` is a `::marker` with `content`.
    pub(super) fn inside_marker_image(&mut self, node: NodeId, style: &ComputedStyle, own: Option<&ComputedStyle>) -> Option<LayoutInputNode> {
        let position = style.inherited.ext.as_deref().and_then(|e| e.extra(makepad_web_css::PropId::ListStylePosition));
        if position != Some("inside") {
            return None;
        }
        let mut replacement = Replacement::default();
        match self.cx.pictures.marker_image(style, own)? {
            build_images::CssImage::Raster(handle, size) => (replacement.content, replacement.intrinsic_size) = (Some(PaintContent::Image(handle)), Some(size)),
            build_images::CssImage::Svg(handle, size) => (replacement.content, replacement.intrinsic_size) = (Some(PaintContent::Svg(handle)), Some(size)),
            build_images::CssImage::Pending => return None,
        }
        let mut image = style.anonymous_block();
        image.box_style.display = Display::Inline;
        Some(element_node(self.generated_id(node), "::marker", image, vec![], replacement, None))
    }

    /// A `<textarea>`'s value as the text of its own inline formatting context, so the UA
    /// sheet's `white-space: pre-wrap` wraps it; the placeholder while the value is empty; and
    /// in the focused one the caret, a zero-advance inline box at the caret's character
    /// (none while `caret-color` is transparent).
    fn textarea_content(&mut self, node: NodeId, data: &ElementData, style: &ComputedStyle, line: f32,
        children: &mut Vec<LayoutInputNode>) {
        let value = control_value(self.cx.dom, node);
        let caret = (self.cx.focus == Some(node)).then(|| self.cx.caret.min(value.chars().count()));
        let split = caret.map_or(value.len(), |c| value.char_indices().nth(c).map_or(value.len(), |(i, _)| i));
        let (before, after) = value.split_at(split);
        if !before.is_empty() {
            children.push(LayoutInputNode::Text { id: self.generated_id(node), text: before.to_string() });
        }
        let caret = caret.and_then(|_| self.textarea_caret(node, style, line));
        // A value ending in a newline still shows the empty line after it: the caret holds it
        // when it stands there, else a box as tall as a line with no width.
        let holds_last_line = caret.is_some() && after.is_empty();
        children.extend(caret);
        if !after.is_empty() {
            children.push(LayoutInputNode::Text { id: self.generated_id(node), text: after.to_string() });
        }
        if value.ends_with('\n') && !holds_last_line {
            children.push(self.textarea_strut(node, style, line, None));
        }
        let placeholder = data.attr("placeholder").filter(|p| value.is_empty() && !p.is_empty());
        if let Some(placeholder) = placeholder {
            let mut shown = style.anonymous_block();
            shown.box_style.display = Display::Inline;
            let inherited = std::sync::Arc::make_mut(&mut shown.inherited);
            inherited.color = PLACEHOLDER;
            textarea_text(inherited);
            let text = LayoutInputNode::Text { id: self.generated_id(node), text: placeholder.replace("\r\n", "\n") };
            children.push(element_node(self.generated_id(node), "::placeholder", shown, vec![text], Replacement::default(), None));
        }
    }

    /// The caret, unless `caret-color` is transparent.
    fn textarea_caret(&mut self, node: NodeId, style: &ComputedStyle, line: f32) -> Option<LayoutInputNode> {
        let color = style.inherited.caret_color.unwrap_or(style.inherited.color);
        (color.a != 0).then(|| self.textarea_strut(node, style, line, Some(color)))
    }

    /// A box as tall as a line and top-aligned in it that moves no text: the caret, one pixel
    /// wide with a negative right margin, or with no `color` an empty one of no width.
    fn textarea_strut(&mut self, node: NodeId, style: &ComputedStyle, line: f32, color: Option<makepad_web_types::Color>) -> LayoutInputNode {
        let mut strut = style.anonymous_block();
        let bs = &mut strut.box_style;
        let width = if color.is_some() { 1.0 } else { 0.0 };
        bs.display = Display::InlineBlock;
        (bs.width, bs.height) = (LengthOrAuto::px(width), LengthOrAuto::px(line));
        bs.margin.right = LengthOrAuto::px(-width);
        bs.misc_mut().vertical_align = makepad_web_css::VerticalAlign::Top;
        let tag = if let Some(color) = color {
            bs.paint_mut().background_color = color;
            "::caret"
        } else {
            "::line-end"
        };
        element_node(self.generated_id(node), tag, strut, vec![], Replacement::default(), None)
    }

    /// Whether `node`'s box is a flex or grid item: its nearest ancestor that is not
    /// `display: contents` is a flex or grid container.
    pub(super) fn in_flex_or_grid(&self, node: NodeId) -> bool {
        let mut at = self.cx.dom.parent(node);
        while let Some(parent) = at {
            match self.cx.styles.elements.get(&parent).map(|s| s.box_style.display) {
                Some(Display::Contents) => at = self.cx.dom.parent(parent),
                Some(d) => return matches!(d, Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid),
                None => return false,
            }
        }
        false
    }

    /// A `<button>` whose layout needs its children as boxes of their own.
    pub(super) fn structured_button(&self, node: NodeId, style: &ComputedStyle) -> bool {
        let (dom, styles) = (self.cx.dom, self.cx.styles);
        matches!(
            style.box_style.display,
            Display::Contents | Display::Grid | Display::InlineGrid | Display::Flex | Display::InlineFlex
        ) || style.box_style.misc.line_clamp.is_some()
            || style.box_style.misc.std_line_clamp.is_some()
            || styles.before.contains_key(&node)
            || styles.after.contains_key(&node)
            || dom.children(node).any(|child| {
                styles.elements.get(&child).is_some_and(|style| style.box_style.display != Display::None)
            })
    }

    /// Fills `replacement` (and `children`, for an `<img>` showing its alternative text) for a
    /// replaced element; `None` for an element that makes no box (`<audio>`, a hidden input).
    pub(super) fn replaced_content(&mut self, node: NodeId, data: &ElementData, style: &ComputedStyle,
        replaced_io: &mut bool, replacement: &mut Replacement, children: &mut Vec<LayoutInputNode>) -> Option<ReplacedFixups> {
        let (dom, styles) = (self.cx.dom, self.cx.styles);
        let tag = data.tag.as_str();
        let mut replaced = *replaced_io;
        let mut svg_intr = None;
        let mut textarea = None;
        // A document in an `<object>`/`<embed>` is laid out like an `<iframe>`.
        // One whose document did not load shows its content (`frames::object_failed`).
        let document = crate::frames::is_document_embed(data) && !self.cx.pictures.images.get(&node)
            .is_some_and(|&i| matches!(self.cx.pictures.states[i], ImageState::Failed));
        replaced |= document;
        if !replaced && data.is_html("object") {
            match self.cx.pictures.images.get(&node).map(|&i| self.cx.pictures.states[i]) {
                Some(ImageState::Raster { handle, size }) => {
                    let idx = self.cx.pictures.images[&node];
                    let (handle, size) = self.cx.pictures.raster_for(idx, handle, size, style);
                    replacement.content = Some(PaintContent::Image(handle));
                    replacement.intrinsic_size = Some(size);
                    replaced = true;
                }
                Some(ImageState::Svg { handle, size, intrinsic }) => {
                    replacement.content = Some(PaintContent::Svg(handle));
                    replacement.intrinsic_size = Some(size);
                    svg_intr = Some(intrinsic);
                    replaced = true;
                }
                Some(ImageState::Pending) => {
                    replacement.intrinsic_size = Some(Size::ZERO);
                    replaced = true;
                }
                Some(ImageState::Failed) | None => {}
            }
        }
        let mut inline_svg_vb_only: Option<(f32, f32)> = None;
        if replaced && tag != "br" && (document || !data.is_html("object")) {
            match (data.ns, tag) {
                (Namespace::Svg, _) => {
                    if let Some(&(handle, _)) = self.cx.pictures.svgs.get(&node) {
                        replacement.content = Some(PaintContent::Svg(handle));
                    }
                    let abs_w = data.attr("width").and_then(crate::svg_embed_props::parse_abs_svg_len);
                    let abs_h = data.attr("height").and_then(crate::svg_embed_props::parse_abs_svg_len);
                    let vb = data
                        .attr("viewBox")
                        .or_else(|| data.attr("viewbox"))
                        .and_then(crate::svg_embed_props::parse_svg_viewbox);
                    let intr = crate::svg_embed_props::SvgIntrinsic::from_parts(abs_w, abs_h, vb);
                    let natural = intr.natural();
                    if abs_w.is_none() && abs_h.is_none() {
                        inline_svg_vb_only = vb;
                    }
                    if abs_w.is_none() && abs_h.is_none() && vb.is_none() && style.box_style.limits.aspect_ratio.ratio.is_some() {
                        replacement.intrinsic_size = Some(Size::ZERO);
                    } else {
                        replacement.natural = Some(natural.into());
                        replacement.intrinsic_size = Some(natural.legacy_size(Size::ZERO));
                    }
                }
                (_, "img") => match self.cx.pictures.images.get(&node).map(|&i| (i, self.cx.pictures.states[i])) {
                    Some((idx, ImageState::Raster { handle, size })) => {
                        let (handle, size) = self.cx.pictures.raster_for(idx, handle, size, style);
                        replacement.content = Some(PaintContent::Image(handle));
                        replacement.intrinsic_size = Some(self.cx.pictures.density_scaled(node, size));
                    }
                    Some((_, ImageState::Svg { handle, size, intrinsic })) => {
                        replacement.content = Some(PaintContent::Svg(handle));
                        replacement.intrinsic_size = Some(self.cx.pictures.density_scaled(node, size));
                        svg_intr = Some(intrinsic);
                    }
                    Some((_, ImageState::Pending)) => replacement.intrinsic_size = Some(Size::ZERO),
                    // A picture that never comes reads as its alternative text.
                    Some((_, ImageState::Failed)) | None => match data.attr("alt").filter(|alt| !alt.is_empty()) {
                        Some(alt) => {
                            let id = self.generated_id(node);
                            children.push(LayoutInputNode::Text { id, text: alt.to_string() });
                        }
                        None => replacement.intrinsic_size = Some(Size::ZERO),
                    },
                },
                (_, "embed") if !document => match self.cx.pictures.images.get(&node).map(|&i| self.cx.pictures.states[i]) {
                    Some(ImageState::Raster { handle, size }) => {
                        let idx = self.cx.pictures.images[&node];
                        let (handle, size) = self.cx.pictures.raster_for(idx, handle, size, style);
                        replacement.content = Some(PaintContent::Image(handle));
                        replacement.intrinsic_size = Some(size);
                    }
                    Some(ImageState::Svg { handle, size, intrinsic }) => {
                        replacement.content = Some(PaintContent::Svg(handle));
                        replacement.intrinsic_size = Some(size);
                        svg_intr = Some(intrinsic);
                    }
                    Some(ImageState::Pending) => replacement.intrinsic_size = Some(Size::ZERO),
                    Some(ImageState::Failed) | None => replacement.intrinsic_size = Some(Size::new(300.0, 150.0)),
                },
                (_, "video") => {
                    if let Some(&(handle, size)) = self.cx.pictures.videos.get(&node) {
                        replacement.content = handle.map(PaintContent::Video);
                        replacement.intrinsic_size = Some(size);
                    }
                    // A poster remains visible until the first frame, even when
                    // the video's own dimensions already determine layout.
                    if replacement.content.is_none() {
                        match self.cx.pictures.images.get(&node).map(|&i| self.cx.pictures.states[i]) {
                            Some(ImageState::Raster { handle, size }) => {
                                replacement.content = Some(PaintContent::Image(handle));
                                replacement.intrinsic_size.get_or_insert(size);
                            }
                            Some(ImageState::Svg { handle, size, intrinsic }) => {
                                replacement.content = Some(PaintContent::Svg(handle));
                                if replacement.intrinsic_size.is_none() {
                                    replacement.intrinsic_size = Some(size);
                                    svg_intr = Some(intrinsic);
                                }
                            }
                            _ => {
                                replacement.intrinsic_size.get_or_insert(Size::new(300.0, 150.0));
                            }
                        }
                    }
                }
                (_, "canvas") => {
                    let (w,h) = self.cx.pictures.placeholder_sizes.get(&node).copied()
                        .unwrap_or_else(||crate::canvas2d::canvas_attribute_dimensions(data));
                    replacement.intrinsic_size = Some(Size::new(w as f32,h as f32));
                    replacement.content = self.cx.pictures.canvases.get(&node).copied().map(PaintContent::Canvas);
                }
                // An image button shows its picture once it has one.
                (_, "input") if input_type(data) == "image" && matches!(self.cx.pictures.images.get(&node)
                    .map(|&i| self.cx.pictures.states[i]), Some(ImageState::Raster { .. } | ImageState::Svg { .. })) => {
                    let idx = self.cx.pictures.images[&node];
                    match self.cx.pictures.states[idx] {
                        ImageState::Raster { handle, size } => {
                            let (handle, size) = self.cx.pictures.raster_for(idx, handle, size, style);
                            replacement.content = Some(PaintContent::Image(handle));
                            replacement.intrinsic_size = Some(self.cx.pictures.density_scaled(node, size));
                        }
                        ImageState::Svg { handle, size, intrinsic } => {
                            replacement.content = Some(PaintContent::Svg(handle));
                            replacement.intrinsic_size = Some(self.cx.pictures.density_scaled(node, size));
                            svg_intr = Some(intrinsic);
                        }
                        _ => {}
                    }
                }
                (_, "input") => replacement.content = Some(PaintContent::Form(self.input(node, data)?.into())),
                (_, "button") => {
                    replacement.content = Some(PaintContent::Form(Arc::new(FormControlKind::Button {
                        label: collapsed(&rendered_text(dom, styles, node)),
                        pressed: data.pseudo.contains(PseudoState::ACTIVE),
                    })));
                }
                (_, "textarea") => {
                    let font = style.inherited.font();
                    let side = |name: &str, default: f32| {
                        data.attr(name).and_then(|v| v.trim().parse::<u16>().ok()).map_or(default, f32::from)
                    };
                    let advance = self.cx.measurer.measure_width(&font, "0");
                    let line = style.inherited.line_height_px(self.cx.measurer.font_metrics(&font).line_height);
                    let (cols, rows) = (side("cols", 20.0) * advance, side("rows", 2.0) * line);
                    let vertical = style.inherited.writing_mode().is_vertical();
                    let fit_width = !matches!(style.box_style.position, makepad_web_css::Position::Absolute
                        | makepad_web_css::Position::Fixed) && !self.in_flex_or_grid(node);
                    textarea = Some(TextareaFix {
                        size: if vertical { Size::new(rows, cols) } else { Size::new(cols, rows) },
                        focused: self.cx.focus == Some(node),
                        fit_width,
                    });
                    self.textarea_content(node, data, style, line, children);
                }
                (_, "select") => {
                    let options = options(dom, node);
                    let label = selected_option(dom, node, &options).map(|i| options[i].label.clone());
                    replacement.content = Some(PaintContent::Form(Arc::new(FormControlKind::Select { selected_label: label.unwrap_or_default() })));
                }
                (_, "audio") => return None,
                // A responsive `<iframe>` takes its child document's size on its `frame-sizing` axis.
                _ => replacement.intrinsic_size = Some(crate::observers_js::frame_natural_size(data, style,
                    self.cx.pictures.frame_natural.get(&node).copied())),
            }
        }
        if let Some(intr) = svg_intr {
            let mut natural = intr.natural();
            if data.is_html("img") {
                if let Some(&density) = self.cx.pictures.densities.get(&node) {
                    natural.width = natural.width.map(|w| w / density);
                    natural.height = natural.height.map(|h| h / density);
                }
            }
            replacement.natural = Some(natural.into());
        }
        *replaced_io = replaced;
        Some(ReplacedFixups { svg_intr, inline_svg_vb_only, textarea })
    }

    /// The used-style adjustments of a styled replaced box: `viewBox` pictures, remembered sizes,
    /// SVG fallback ratios and `object-fit` for SVGs without intrinsic dimensions.
    pub(super) fn adjust_replaced(&self, node: NodeId, data: &ElementData, replaced: bool, used: &mut Cow<'_, ComputedStyle>,
        replacement: &mut Replacement, fix: ReplacedFixups) {
        let ReplacedFixups { svg_intr, inline_svg_vb_only, textarea } = fix;
        if let Some(fix) = textarea {
            size_textarea(used.to_mut(), &fix);
        }
        if self.cx.focus == Some(node) && crate::editable::is_editable(self.cx.dom, node) {
            clip_text_overflow(&mut used.to_mut().box_style);
        }
        if used.box_style.ext.is_some() {
            apply_used_view_box(&mut used.to_mut().box_style, replacement);
            crate::observers_js::apply_remembered(used.to_mut(), self.cx.pictures.remembered.get(&node).copied().unwrap_or_default());
        }
        if let Some(&held) = self.cx.pictures.transition_scopes.get(&node) {
            crate::view_transitions_paint::contain_scope(used.to_mut(), held);
        }
        if !replaced && data.is_html("button") && used.box_style.display == Display::Flex && used.box_style.width == LengthOrAuto::Auto {
            used.to_mut().box_style.width = LengthOrAuto::MaxContent;
        }
        // A control fits its contents even as a block (HTML §15.5.1).
        if !replaced && data.is_html("input") && used.box_style.width == LengthOrAuto::Auto && !self.in_flex_or_grid(node) {
            used.to_mut().box_style.width = LengthOrAuto::FitContent(None);
        }
        if let Some((vw, vh)) = inline_svg_vb_only {
            let used = used.to_mut();
            if used.box_style.limits.aspect_ratio.auto {
                used.box_style.limits_mut().aspect_ratio = makepad_web_css::AspectRatio { auto: true, ratio: Some((vw, vh)) };
            }
            let is_auto_or_intrinsic = |l: &LengthOrAuto| {
                matches!(
                    l,
                    LengthOrAuto::Auto | LengthOrAuto::MaxContent | LengthOrAuto::MinContent | LengthOrAuto::FitContent(_)
                )
            };
            let has_height_constraint =
                !matches!(used.box_style.limits.min_height, LengthOrAuto::Auto)
                    || !matches!(used.box_style.limits.max_height, LengthOrAuto::Auto);
            if is_auto_or_intrinsic(&used.box_style.width) && is_auto_or_intrinsic(&used.box_style.height) {
                if has_height_constraint {
                    replacement.intrinsic_size = Some(Size::new(vw, vh));
                } else if self.in_flex_or_grid(node) {
                    // A flex or grid item fills its line or area less its margins, and its
                    // flex basis follows from that, not from the container's whole width.
                    used.box_style.width = LengthOrAuto::Stretch(None);
                } else {
                    used.box_style.width = LengthOrAuto::Length(LengthPercentage::Percent(100.0));
                }
            }
        }
        // CSS 2.1 §10.3.2 & SVG Integration: an `<object>` SVG without a viewBox has no
        // intrinsic ratio; omitted/percentage width resolves to 100% of the containing block
        // and omitted/percentage height defaults to 150px without scaling via a 2:1 fallback.
        if let Some(intr) = svg_intr {
            let used = used.to_mut();
            if data.is_html("object") && !intr.has_viewbox && (intr.abs_w.is_none() || intr.abs_h.is_none()) {
                if used.box_style.width == LengthOrAuto::Auto {
                    used.box_style.width = LengthOrAuto::Length(match intr.abs_w {
                        Some(w) => LengthPercentage::Px(w),
                        None => LengthPercentage::Percent(100.0),
                    });
                }
                if used.box_style.height == LengthOrAuto::Auto {
                    used.box_style.height = LengthOrAuto::px(intr.abs_h.unwrap_or(150.0));
                }
            }
            // CSS Images 3 §4.5 & §5.3.1: `object-fit` sizing for SVGs missing intrinsic dimensions.
            if intr.abs_w.is_none() && intr.abs_h.is_none() {
                if intr.has_viewbox {
                    if matches!(used.box_style.misc.object_fit, ObjectFit::None | ObjectFit::ScaleDown) {
                        used.box_style.misc_mut().object_fit = ObjectFit::Contain;
                    }
                } else {
                    used.box_style.misc_mut().object_fit = ObjectFit::Fill;
                }
            } else if !intr.has_viewbox
                && (intr.abs_w.is_none() || intr.abs_h.is_none())
                && matches!(used.box_style.misc.object_fit, ObjectFit::Contain | ObjectFit::Cover)
            {
                used.box_style.misc_mut().object_fit = ObjectFit::Fill;
            }
        }
    }

    fn input(&mut self, node: NodeId, data: &ElementData) -> Option<FormControlKind> {
        let kind = input_type(data);
        let label = |fallback: &str| data.attr("value").unwrap_or(fallback).to_string();
        let button = |label: String| FormControlKind::Button { label, pressed: data.pseudo.contains(PseudoState::ACTIVE) };
        Some(match kind.as_str() {
            "range" => {
                let params = range_params(data);
                FormControlKind::Range { value: params.progress(params.value(data)), focused: self.cx.focus == Some(node),
                    active: data.pseudo.contains(PseudoState::ACTIVE) }
            }
            "hidden" => return None,
            "checkbox" => FormControlKind::Checkbox { checked: is_checked(data) },
            "radio" => FormControlKind::Radio { checked: is_checked(data) },
            "submit" => button(label("Submit")),
            "reset" => button(label("Reset")),
            "button" => button(label("")),
            "image" => button(data.attr("alt").unwrap_or("Submit").to_string()),
            "file" => button("Choose File".to_string()),
            _ => self.text_field(node, data, kind == "password"),
        })
    }

    fn text_field(&mut self, node: NodeId, data: &ElementData, password: bool) -> FormControlKind {
        let value = control_value(self.cx.dom, node);
        let focused = self.cx.focus == Some(node);
        let caret = if focused { self.cx.caret.min(value.chars().count()) } else { 0 };
        FormControlKind::TextInput {
            value,
            placeholder: data.attr("placeholder").unwrap_or("").to_string(),
            password,
            focused,
            caret,
        }
    }
}

fn clip_text_overflow(bs: &mut makepad_web_css::BoxStyle) {
    bs.misc_mut().text_overflow = makepad_web_css::TextOverflow::Clip;
    if let Some(ext) = &mut bs.ext {
        ext.set_extra(makepad_web_css::PropId::TextOverflow, None);
        ext.text_overflow_str = None;
    }
}

/// A `<textarea>`'s used style (HTML §15.5.16). Its `cols` × `rows` size each `auto` axis:
/// as `contain-intrinsic-*` under size containment where it can, so an `auto` size still
/// stretches where its container or both insets ask, else (an intrinsic-keyword inline size,
/// which follows the value) as the block size itself. Its text scrolls where `overflow` would let
/// it spill, and `line-clamp` does not apply to it.
pub(super) fn size_textarea(used: &mut ComputedStyle, fix: &TextareaFix) {
    use makepad_web_css::{BoxSizing, ContainerType, Overflow, PropId};
    let vertical = used.inherited.writing_mode().is_vertical();
    let bs = &mut used.box_style;
    let keyword = |l: &LengthOrAuto| matches!(l, LengthOrAuto::MinContent | LengthOrAuto::MaxContent | LengthOrAuto::FitContent(_));
    let (inline, block) = if vertical { (&bs.height, &bs.width) } else { (&bs.width, &bs.height) };
    let (inline_auto, block_auto, inline_keyword) = (*inline == LengthOrAuto::Auto, *block == LengthOrAuto::Auto, keyword(inline));
    let (skips, container) = (bs.skips_contents(), bs.fx.container_type);
    let ext = bs.ext.get_or_insert_with(Default::default);
    let contain = ext.extra(PropId::Contain).filter(|c| *c != "none").map(str::to_owned);
    let has = |w: &str| contain.as_deref().is_some_and(|c| c.split_ascii_whitespace().any(|c| c == w || c == "strict"));
    // The axes the author's own containment sizes: both under `size` (or `strict`) and where the
    // contents are skipped, only the inline one under `inline-size`.
    let author_block = skips || container == ContainerType::Size || has("size");
    let author_inline = author_block || container == ContainerType::InlineSize || has("inline-size");
    let (author_width, author_height) = if vertical { (author_block, author_inline) } else { (author_inline, author_block) };
    let wanted = match (inline_auto, block_auto && !inline_keyword) {
        (_, true) => Some("size"),
        (true, false) => Some("inline-size"),
        (false, false) => None,
    };
    if let Some(wanted) = wanted.filter(|w| !author_block && !has(w)) {
        ext.set_extra(PropId::Contain, Some(contain.map_or_else(|| wanted.to_owned(), |c| format!("{c} {wanted}"))));
    }
    // An author's `contain-intrinsic-size` applies only on an axis of the author's own size
    // containment.
    let axes = [(PropId::ContainIntrinsicWidth, fix.size.width, author_width), (PropId::ContainIntrinsicHeight, fix.size.height, author_height)];
    for (id, px, author) in axes {
        if !author || ext.extra(id).is_none_or(|v| v == "none") {
            ext.set_extra(id, Some(format!("{px}px")));
        }
    }
    if fix.focused {
        clip_text_overflow(bs);
    }
    if block_auto && inline_keyword && !author_block {
        let px = |l: &LengthPercentage| if let LengthPercentage::Px(v) = l { *v } else { 0.0 };
        let (p, b) = (&bs.padding, &bs.border_width);
        let edges = match (bs.limits.box_sizing, vertical) {
            (BoxSizing::BorderBox, false) => px(&p.top) + px(&p.bottom) + b.top + b.bottom,
            (BoxSizing::BorderBox, true) => px(&p.left) + px(&p.right) + b.left + b.right,
            _ => 0.0,
        };
        let size = LengthOrAuto::px(if vertical { fix.size.width } else { fix.size.height } + edges);
        if vertical { bs.width = size } else { bs.height = size }
    }
    if fix.fit_width && !vertical && bs.width == LengthOrAuto::Auto {
        bs.width = LengthOrAuto::FitContent(None);
    }
    if bs.overflow_x == Overflow::Visible && bs.overflow_y == Overflow::Visible {
        (bs.overflow_x, bs.overflow_y) = (Overflow::Auto, Overflow::Auto);
    }
    (bs.misc_mut().line_clamp, bs.misc_mut().std_line_clamp) = (None, None);
    textarea_text(std::sync::Arc::make_mut(&mut used.inherited));
}

/// A text control's value always keeps its spaces and newlines; only its wrapping follows
/// `white-space`.
fn textarea_text(inherited: &mut makepad_web_css::InheritedStyle) {
    use makepad_web_css::WhiteSpace;
    inherited.white_space = match inherited.white_space {
        WhiteSpace::Normal | WhiteSpace::PreLine => WhiteSpace::PreWrap,
        WhiteSpace::NoWrap => WhiteSpace::Pre,
        kept => kept,
    };
}

#[cfg(test)]
mod tests {
    use crate::tree_build::layout_id;
    use crate::{PageSession, RuntimeConfig};
    use makepad_web_layout::{LineItem, PaintableTree};
    use makepad_web_types::{FixedTextMeasurer, PageCommand, Size};

    #[test]
    fn object_view_box_runtime_encodes_natural_size_for_img_and_content_url_and_preserves_cssom() {
        use makepad_web_css::{LengthPercentage::Px, ObjectViewBox, PropId};
        use makepad_web_layout::PaintContent;

        // A 100×50 RGB PNG shared by the HTML and CSS image loaders.
        let png = concat!("data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAGQAAAAyCAIAAAAlV+npAAAAJUlEQVR42u3BMQEAAADCoPVP",
            "bQo/oAAAAAAAAAAAAAAAAAAA4GE6ygABkAZDvgAAAABJRU5ErkJggg==");
        let raw = "inset(0px 0px 0px 50%)";
        let html = format!(r#"<!doctype html><style>
            img, #content, #host::before {{ display:block; width:100px; height:auto; object-view-box:{raw} }}
            #host::before {{ content:image-set(url('{png}') 1x) }}
            #empty {{ object-view-box:inset(50% 0 50% 0) }}
            </style><img id=img src="{png}"><div id=content style="content:image-set(url('{png}') 1x)"></div>
            <div id=host></div><img id=empty src="{png}">"#);
        let mut p = PageSession::new(Size::new(400.0, 400.0), RuntimeConfig { enable_js: false, ..Default::default() });
        p.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html }, &mut FixedTextMeasurer);
        let [img, content, host, empty] = ["img", "content", "host", "empty"].map(|id|
            p.host.page.dom.get_element_by_id(p.host.page.doc, id).expect("fixture element"));
        let tree = p.paint_tree();
        let img_box = tree.find(layout_id(img)).expect("img box");
        assert_eq!((img_box.content_box.width, img_box.content_box.height), (100.0, 100.0), "auto height uses the cropped ratio");
        let before = tree.nodes.iter().find(|n| n.id.and_then(|id| p.host.owners.get(&id)) == Some(&host)
            && matches!(n.content, PaintContent::Image(_))).expect("::before picture");
        for (label, node) in [("img", img_box), ("content", tree.find(layout_id(content)).expect("content box")), ("::before", before)] {
            let bs = &node.style.box_style;
            assert!(matches!(node.content, PaintContent::Image(_)), "{label} shows the raster picture");
            assert_eq!(node.intrinsic_size(), Some(Size::new(50.0, 50.0)), "{label} uses the view size for layout");
            assert_eq!(bs.ext.as_ref().and_then(|e| e.extra(PropId::ObjectViewBox)), Some("inset(0px 0px 0px 50px 100px 50px)"),
                "{label} records the natural size for paint");
            assert_eq!(bs.object_view_box(), ObjectViewBox::Inset { edges: [Px(0.0), Px(0.0), Px(0.0), Px(50.0)] },
                "{label} retains its resolved edges");
        }
        let cascaded = &p.host.styles.elements[&img].box_style;
        assert_eq!(cascaded.ext.as_ref().and_then(|e| e.extra(PropId::ObjectViewBox)), Some(raw), "CSSOM retains the percentage");
        let empty = tree.find(layout_id(empty)).expect("empty-view img box");
        assert_eq!(empty.intrinsic_size(), Some(Size::new(100.0, 50.0)), "an empty crop keeps the original size");
        assert_eq!(empty.style.box_style.ext.as_ref().and_then(|e| e.extra(PropId::ObjectViewBox)), None,
            "an empty crop clears the used property");
    }

    /// The text of each line box of `id`'s block.
    fn lines(tree: &PaintableTree, id: super::LayoutNodeId) -> Vec<String> {
        tree.find(id).expect("the textarea's box").lines.iter().map(|l| l.items.iter()
            .filter_map(|i| if let LineItem::Text(t) = i { Some(t.text.as_str()) } else { None }).collect()).collect()
    }

    #[test]
    fn textarea_pre_wrap_and_text_overflow_uses_real_ifc() {
        let mut p = PageSession::new(Size::new(400., 300.), RuntimeConfig { enable_js: false, ..RuntimeConfig::default() });
        let html = "<style>body{margin:0}textarea{display:block;font-size:10px;line-height:10px;padding:0;border:0;\
            width:40px;height:30px;overflow:hidden}#e{white-space:nowrap;text-overflow:ellipsis}\
            #c{width:auto;height:auto;padding:1px;border:2px solid;box-sizing:border-box}#f{width:auto}</style>\
            <textarea id=t>aaaa bbbb</textarea><textarea id=e>cccccccccccc</textarea><textarea id=c cols=5 rows=3 placeholder=hint></textarea>\
            <div style=display:flex;flex-direction:column;width:100px><textarea id=f></textarea></div><textarea id=n style=white-space:normal>a  b</textarea>\
            <textarea id=l>a\n</textarea><textarea id=i style=width:auto;contain:inline-size;contain-intrinsic-width:90px></textarea>";
        p.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
        let [t, e, c, f, n, l, i] = ["t", "e", "c", "f", "n", "l", "i"].map(|id| p.host.page.dom.get_element_by_id(p.host.page.doc, id).expect("the textarea"));
        let tree = p.paint_tree();
        assert_eq!(lines(tree, layout_id(t)), ["aaaa ", "bbbb"], "pre-wrap wraps the value at its space, which hangs");
        let clipped = lines(tree, layout_id(e));
        assert!(clipped.len() == 1 && clipped[0].ends_with('\u{2026}'), "text-overflow: ellipsis applies to the value: {clipped:?}");
        let sized = tree.find(layout_id(c)).expect("the sized textarea").border_box;
        assert_eq!((sized.width, sized.height), (5. * 6. + 6., 3. * 10. + 6.), "cols × rows, plus padding and border under border-box");
        assert_eq!(lines(tree, layout_id(c)), ["hint"], "an empty textarea shows its placeholder");
        let stretched = tree.find(layout_id(f)).expect("the flex item").border_box;
        assert_eq!(stretched.width, 100., "a column flex container stretches an auto-width textarea");
        assert_eq!(lines(tree, layout_id(n)), ["a  b"], "white-space: normal still keeps the value's spaces");
        assert_eq!(lines(tree, layout_id(l)).len(), 2, "a value ending in a newline keeps its empty last line while blurred");
        let author = tree.find(layout_id(i)).expect("the inline-size contained textarea").border_box;
        assert_eq!(author.width, 90., "an author's contain-intrinsic-width holds under its own inline-size containment");
        // The focused textarea's caret: a box at its character that moves no text.
        let mut events = Vec::new();
        p.set_focus(Some(t), &mut events);
        p.host.input.caret = 7;
        p.host.dirty.layout = true;
        p.host.ensure_layout_for_js();
        let tree = p.paint_tree();
        assert_eq!(lines(tree, layout_id(t)), ["aaaa ", "bbbb"], "the caret moves no text");
        let caret = tree.nodes.iter().find(|n| n.border_box.width == 1. && n.border_box.height == 10.).expect("the caret box").border_box;
        assert_eq!((caret.x, caret.y), (12., 10.), "the caret stands after the 7th character, on the second line");
        p.set_focus(Some(e), &mut events);
        p.host.dirty.layout = true;
        p.host.ensure_layout_for_js();
        let edited = lines(p.paint_tree(), layout_id(e));
        assert!(!edited.concat().contains('\u{2026}'), "a focused textarea clips instead: {edited:?}");
    }
}
