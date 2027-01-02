use crate::{
    image::{ImageRef, ImageWidgetRefExt},
    image_cache::{looks_like_svg, AsyncImageLoad, AsyncSvgLoad, SvgFile, load_svg_file_in_background, load_svg_file_in_background_within, read_image_file, read_image_file_within},
    link_label::LinkLabel,
    makepad_derive_widget::*,
    makepad_draw::*,
    math_view::unknown_math_commands,
    text_flow::TextFlow,
    tip::TipAction,
    widget::*,
    HostGrants, WidgetMatchEvent,
};
use std::{
    borrow::Borrow,
    collections::HashMap,
    ops::Range,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use pulldown_cmark::{
    Alignment, CodeBlockKind, Event as MdEvent, HeadingLevel, Options, Parser, Tag, TagEnd,
};

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    mod.widgets.MarkdownLinkBase = #(MarkdownLink::register_widget(vm))

    mod.widgets.MarkdownBase = #(Markdown::register_widget(vm))

    mod.widgets.MarkdownLink = set_type_default() do mod.widgets.MarkdownLinkBase{
        width: Fit height: Fit
        align: Align{x: 0. y: 0.}

        label_walk: Walk{width: Fit height: Fit}

        draw_icon +: {
            hover: instance(0.0)
            pressed: instance(0.0)

            get_color: fn() {
                return mix(
                    mix(
                        theme.color_label_inner,
                        theme.color_label_inner_hover,
                        self.hover
                    ),
                    theme.color_label_inner_down,
                    self.pressed
                )
            }
        }

        animator: Animator{
            hover: {
                default: @off
                off: AnimatorState{
                    from: {all: Forward {duration: 0.1}}
                    apply: {
                        draw_bg: {pressed: 0.0 hover: 0.0}
                        draw_icon: {pressed: 0.0 hover: 0.0}
                        draw_text: {pressed: 0.0 hover: 0.0}
                    }
                }

                on: AnimatorState{
                    from: {
                        all: Forward {duration: 0.1}
                        pressed: Forward {duration: 0.01}
                    }
                    apply: {
                        draw_bg: {pressed: 0.0 hover: snap(1.0)}
                        draw_icon: {pressed: 0.0 hover: snap(1.0)}
                        draw_text: {pressed: 0.0 hover: snap(1.0)}
                    }
                }

                pressed: AnimatorState{
                    from: {all: Forward {duration: 0.2}}
                    apply: {
                        draw_bg: {pressed: snap(1.0) hover: 1.0}
                        draw_icon: {pressed: snap(1.0) hover: 1.0}
                        draw_text: {pressed: snap(1.0) hover: 1.0}
                    }
                }
            }
        }

        draw_bg +: {
            pressed: instance(0.0)
            hover: instance(0.0)

            pixel: fn() {
                let sdf = Sdf2d.viewport(self.pos * self.rect_size)
                let offset_y = 1.0
                sdf.move_to(0. self.rect_size.y-offset_y)
                sdf.line_to(self.rect_size.x self.rect_size.y-offset_y)
                return sdf.stroke(mix(
                    theme.color_label_inner,
                    theme.color_label_inner_down,
                    self.pressed
                ), mix(0.0, 0.8, self.hover))
            }
        }

        draw_text +: {
            pressed: instance(0.0)
            hover: instance(0.0)

            color_hover: uniform(theme.color_label_inner_hover)
            color_pressed: uniform(theme.color_label_inner_down)

            color: theme.color_label_inner
            text_style: theme.font_regular{
                font_size: theme.font_size_p
            }
            get_color: fn() {
                return mix(
                    mix(
                        self.color,
                        self.color_hover,
                        self.hover
                    ),
                    self.color_pressed,
                    self.pressed
                )
            }
        }
    }

    mod.widgets.Markdown = set_type_default() do mod.widgets.MarkdownBase{
        width: Fill height: Fit
        // Restated from TextFlow rather than inherited. These reach TextFlow
        // through a Rust `#[deref]`, not through the prototype chain, so on a
        // reload -- and a theme switch is a reload -- any of them this block
        // does not name is reset to its FIELD TYPE's default instead of to
        // what TextFlow's own block says. The `Layout` default flows Right,
        // which laid every table row side by side: the header took the whole
        // width, each body row was left zero wide, and a table drew its box
        // and its header and nothing else. `heading_margin` and
        // `paragraph_margin` went to zero the same way.
        table_walk: Walk{width: Fill, height: Fit}
        table_layout: Layout{flow: Flow.Down}
        table_row_walk: Walk{width: Fill, height: Fit}
        table_row_layout: Layout{flow: Flow.Right}
        table_cell_layout: Layout{
            flow: Flow.Right{wrap: true}
            padding: Inset{left: 6, right: 6, top: 4, bottom: 4}
        }
        heading_margin: Inset{top: 1.0, bottom: 0.1}
        paragraph_margin: Inset{top: 0.33, bottom: 0.33}

        flow: Flow.Right{wrap: true}
        padding: theme.mspace_1

        font_size: theme.font_size_p
        font_color: theme.color_label_inner

        paragraph_spacing: 16
        pre_code_spacing: 8
        inline_code_padding: theme.mspace_1
        inline_code_margin: theme.mspace_1
        heading_base_scale: 1.8

        draw_text +: {
            color: theme.color_label_inner
        }

        text_style_normal: theme.font_regular{
            font_size: theme.font_size_p
        }

        text_style_italic: theme.font_italic{
            font_size: theme.font_size_p
        }

        text_style_bold: theme.font_bold{
            font_size: theme.font_size_p
        }

        text_style_bold_italic: theme.font_bold_italic{
            font_size: theme.font_size_p
        }

        text_style_fixed: theme.font_code{
            font_size: theme.font_size_p
        }

        code_layout: Layout{
            flow: Flow.Right{wrap: true}
            padding: Inset{left: theme.space_3, right: theme.space_3, top: theme.space_2, bottom: 10}
        }
        code_walk: Walk{width: Fill height: Fit}

        quote_layout: Layout{
            flow: Flow.Right{wrap: true}
            padding: Inset{left: theme.space_3, right: theme.space_3, top: theme.space_2, bottom: theme.space_2}
        }
        quote_walk: Walk{width: Fill height: Fit}

        list_item_layout: Layout{
            flow: Flow.Right{wrap: true}
            padding: theme.mspace_1
        }
        list_item_walk: Walk{
            height: Fit width: Fill
        }

        sep_walk: Walk{
            width: Fill height: 4.
            margin: theme.mspace_v_1
        }

        draw_block +: {
            line_color: theme.color_label_inner
            sep_color: theme.color_shadow
            quote_bg_color: theme.color_bg_highlight
            quote_fg_color: theme.color_label_inner
            code_color: theme.color_bg_highlight
            selection_color: theme.color_selection_focus
            table_header_bg_color: theme.color_bg_highlight
            table_border_color: theme.color_shadow
            space_1: uniform(theme.space_1)
            space_2: uniform(theme.space_2)
        }

        link := mod.widgets.MarkdownLink{}
        /** An inline `![alt](src)` image, sized by the Markdown to the
         * picture's natural size, scaled down to the available width. */
        inline_image := mod.widgets.Image{width: Fit height: Fit}
        image_unavailable := mod.widgets.Label{
            width: Fit height: Fit
            text: "image not available"
            selectable: false
        }
    }
}

/// The state of a list at a given nesting level.
struct ListState {
    // Current item number for ordered lists.
    current_number: u64,
    // Start number for ordered lists, None for unordered.
    start_number: Option<u64>,
}

#[derive(Script, Widget)]
pub struct Markdown {
    #[source]
    source: ScriptObjectRef,
    #[deref]
    pub text_flow: TextFlow,
    #[live]
    body: ArcStringMut,
    /// What `body` parsed to; None when it may have changed since.
    #[rust]
    events: Option<Vec<(MdEvent<'static>, Range<usize>)>>,
    /// The open lists, and the open table's column alignments, of a draw: kept for their storage.
    #[rust]
    list_stack: Vec<ListState>,
    #[rust]
    table_alignments: Vec<Alignment>,
    #[live]
    paragraph_spacing: f64,
    #[live]
    pre_code_spacing: f64,
    #[live(false)]
    use_code_block_widget: bool,
    #[rust]
    in_code_block: bool,
    #[rust]
    code_block_string: String,
    #[rust]
    in_splash_block: bool,
    #[rust]
    splash_block_string: String,
    /// Draw `$..$` and `$$..$$` as typeset math (the `inline_math` and
    /// `display_math` templates) instead of code. A formula with commands
    /// the math subset does not know draws as its source in code style, with
    /// a hover tip naming them (when the flow tracks its text).
    #[live(false)]
    use_math_widget: bool,
    /// Per formula text: its tip (None: it typesets) and the draw that last
    /// used it; entries the last draw did not use are dropped.
    #[rust]
    math_checks: HashMap<String, (Option<Arc<str>>, u64)>,
    #[rust]
    math_pass: u64,
    /// The formulas drawn as source this draw: their flat range and tip.
    #[rust]
    math_tips: Vec<(Range<usize>, Arc<str>)>,
    /// The flat range of the formula whose tip the pointer raised.
    #[rust]
    math_tip_hovered: Option<Range<usize>>,
    #[live]
    heading_base_scale: f64,
    /// Fetch HTTP images when the owner and the VM allow them. Off by default.
    #[live(false)]
    load_http_images: bool,
    /// Draw `[text](url)` links as text in the flow, in `link_color`, the
    /// hovered one (`set_hovered_link`) underlined, instead of link widgets.
    /// The host hit-tests them through the selection API (the flow takes no
    /// presses for them), so a drag over a link still selects.
    #[live(false)]
    inline_links: bool,
    #[live]
    link_color: Vec4f,
    #[rust]
    hovered_link: Option<String>,
    /// Each inline image widget's source and the image-cache key its load
    /// completes under (`None` when it loaded synchronously or not at all),
    /// so a redraw does not request the same source again.
    #[rust]
    image_requests: HashMap<WidgetUid, (String, Option<PathBuf>)>,
    /// The inline image widgets drawn this pass; requests of the others are
    /// dropped at the end of the draw.
    #[rust]
    images_drawn: Vec<WidgetUid>,
    /// The body's image destinations resolved, in draw order: a redraw reads them back. New
    /// folders or a new resolver empty it.
    #[rust]
    image_sources: Vec<ResolvedImage>,
    /// The folders a local image source is read from; `None` names no relative file.
    #[rust]
    picture_dirs: Option<PictureDirs>,
    #[rust]
    image_resolver: Option<ImageResolver>,
}

impl ScriptHook for Markdown {
    fn on_after_apply(&mut self, _vm: &mut ScriptVm, _apply: &Apply, _scope: &mut Scope, _value: ScriptValue) {
        self.events = None;
    }
}

impl Widget for Markdown {
    fn semantics(&self, cx: &Cx, node: &mut a11y_tree::Node) {
        let _ = cx;
        node.role = a11y_tree::Role::Document;
        makepad_platform::a11y::set_string(&mut node.name, &self.text());
    }

    fn is_interactive(&self) -> bool {
        false
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        self.text_flow.handle_event(cx, event, scope);
        // An inline image's decode landed (its widget took the texture while
        // handling the same actions): lay the text out again around it.
        if let Event::Actions(actions) = event {
            let mut image_loaded = false;
            for action in actions {
                if let Some(load) = action.downcast_ref::<AsyncImageLoad>() {
                    image_loaded |= self.image_requests.values()
                        .any(|(_, key)| key.as_deref() == Some(load.image_path.as_path()));
                } else if let Some(load) = action.downcast_ref::<AsyncSvgLoad>() {
                    let before = self.image_requests.len();
                    self.image_requests.retain(|_, (_, key)| key.as_deref() != Some(load.path.as_path()));
                    image_loaded |= self.image_requests.len() != before;
                }
            }
            if image_loaded {
                self.redraw(cx);
            }
        }
        if self.math_tips.is_empty() && self.math_tip_hovered.is_none() {
            return;
        }
        match event {
            Event::MouseMove(event) => {
                let shift = self.text_flow.drawn_shift(cx);
                let over = self.math_tips.iter().find_map(|(range, tip)| {
                    self.text_flow
                        .selection_rects(range.start, range.end)
                        .into_iter()
                        .find_map(|mut rect| {
                            rect.pos += shift;
                            rect.contains(event.abs).then_some((range, tip, rect))
                        })
                });
                if self.math_tip_hovered.as_ref() == over.as_ref().map(|(range, _, _)| *range) {
                    return;
                }
                self.math_tip_hovered = over.as_ref().map(|(range, _, _)| (*range).clone());
                let action = match over {
                    Some((_, tip, rect)) => TipAction::HoverIn(tip.to_string(), rect),
                    None => TipAction::HoverOut,
                };
                cx.widget_action(self.widget_uid(), action);
            }
            Event::MouseLeave(_) => {
                if self.math_tip_hovered.take().is_some() {
                    cx.widget_action(self.widget_uid(), TipAction::HoverOut);
                }
            }
            _ => {}
        }
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        self.images_drawn.clear();
        self.math_pass = self.math_pass.wrapping_add(1);
        self.math_tips.clear();

        self.begin(cx, walk);
        self.process_markdown_doc(cx);
        self.end(cx);

        let drawn = &self.images_drawn;
        self.image_requests.retain(|uid, _| drawn.contains(uid));
        let pass = self.math_pass;
        self.math_checks.retain(|_, (_, used)| *used == pass);

        DrawStep::done()
    }

    fn text(&self) -> String {
        self.body.as_ref().to_string()
    }

    fn set_text(&mut self, cx: &mut Cx, v: &str) {
        if self.body.as_ref() != v {
            self.body.set(v);
            self.events = None;
            self.redraw(cx);
        }
    }
}

/// One run the flow drew while walking markdown events, mapped back to the
/// source the events were parsed from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MarkdownPiece {
    /// Byte range in the source.
    pub src: Range<usize>,
    /// Byte range in the flow's text.
    pub flat: Range<usize>,
    /// The flow's text spells `src` byte for byte. Otherwise the run stands
    /// for `src` as a whole (an entity, a line break, an image).
    pub identity: bool,
}

/// Colours the text of a code block by its language.
pub trait CodeHighlight {
    /// Appends `(byte range in text, colour)` spans for `text` written in
    /// `language`, ascending and disjoint. Text in no span keeps the code
    /// colour.
    fn highlight(&self, language: &str, text: &str, spans: &mut Vec<(Range<usize>, Vec4f)>);
}

/// A host's hooks into a markdown walk ([`Markdown::draw_events`]): what the
/// flow drew, mapped back to the source; caret places where nothing is
/// drawn; coloured code; and a drawing for every piece of source the plain
/// widget leaves out (HTML shows as muted literal text, task markers and
/// footnotes draw), so no source is hidden from an editor.
#[derive(Default)]
pub struct MarkdownHost<'a> {
    /// Filled by the walk: every run the flow drew, in order. The flow must
    /// track its text (`selectable`) for the flat ranges to mean anything.
    pub pieces: Vec<MarkdownPiece>,
    /// Source offsets that need a caret rect where no text is: an empty
    /// paragraph, heading or item, or a blank line after the last block.
    /// The walk fills in each rect, in draw-time coordinates; a place inside
    /// no empty block gets an empty line after everything else.
    pub anchors: Vec<(usize, Option<Rect>)>,
    /// Colours code blocks.
    pub highlight: Option<&'a dyn CodeHighlight>,
    /// The number footnote references show.
    pub footnote_number: Option<&'a dyn Fn(&str) -> Option<usize>>,
    /// The number of the first item of the outermost ordered list, when the
    /// events are items cut from a longer list.
    pub list_start: Option<u64>,
    /// The events continue a document drawn above them (the next part of
    /// it): their first block keeps the spacing above it.
    pub follows_block: bool,
    /// Pictures supplied by the host, keyed by the parsed destination. A missing
    /// entry loads normally. An entry containing `None` displays its alt text.
    pub pictures: Option<&'a HashMap<String, Option<Texture>>>,
    /// SVG bytes supplied by the host under the same parsed destinations.
    pub svg_pictures: Option<&'a HashMap<String, Option<Arc<Vec<u8>>>>>,
    /// The formula (its source range, delimiters included) the caret stands
    /// in: drawn as its source in code style, mapped byte for byte, instead
    /// of typeset.
    pub open_math: Option<Range<usize>>,
}

impl MarkdownHost<'_> {
    fn piece(&mut self, src: Range<usize>, flat: Range<usize>, identity: bool) {
        if !flat.is_empty() {
            self.pieces.push(MarkdownPiece {
                src,
                flat,
                identity,
            });
        }
    }
}

/// Draws `text` (whose source is `src`) and records what the flow drew.
fn draw_mapped(
    cx: &mut Cx2d,
    tf: &mut TextFlow,
    host: &mut Option<&mut MarkdownHost<'_>>,
    source: &str,
    text: &str,
    src: Range<usize>,
) {
    let drawn = tf.draw_text_range(cx, text);
    let (Some(host), Some(drawn)) = (host.as_deref_mut(), drawn) else {
        return;
    };
    let after = tf.text_len();
    let flat = after.saturating_sub(drawn.len())..after;
    // The event's text sits in the source as it is, or the run stands for its
    // whole source (an entity, text the parser made).
    let identity = source.get(src.start..src.start + text.len()) == Some(text);
    if identity {
        host.piece(src.start + drawn.start..src.start + drawn.end, flat, true);
    } else {
        host.piece(src, flat, false);
    }
}

/// The colour source shows in when the renderer has no drawing for it.
fn muted(color: Vec4f) -> Vec4f {
    vec4(color.x, color.y, color.z, color.w * 0.55)
}

/// What a walk keeps about formulas: whether they typeset, each one's check
/// (kept for this draw), and the tips of those drawn as source.
struct MathChecks<'a> {
    use_widget: bool,
    checks: &'a mut HashMap<String, (Option<Arc<str>>, u64)>,
    pass: u64,
    tips: &'a mut Vec<(Range<usize>, Arc<str>)>,
}

/// Draws a formula (`text`, whose source with its delimiters is `src`):
/// typeset by the `inline_math` or `display_math` item; as its content in
/// code style, with a tip, when the math subset cannot typeset it; and when
/// it is the formula a host has open, as its source, delimiters included,
/// mapped byte for byte so a caret edits it as text.
#[allow(clippy::too_many_arguments)]
fn draw_formula(
    cx: &mut Cx2d,
    tf: &mut TextFlow,
    host: &mut Option<&mut MarkdownHost<'_>>,
    source: &str,
    text: &str,
    src: Range<usize>,
    display: bool,
    math: MathChecks<'_>,
) {
    let flat_start = tf.text_len();
    let open = host.as_deref().is_some_and(|host| host.open_math.as_ref() == Some(&src));
    if let (true, Some(spelled)) = (open, source.get(src.clone())) {
        if display {
            tf.begin_code(cx);
            tf.fixed.push();
            draw_mapped(cx, tf, host, source, spelled, src.clone());
            tf.fixed.pop();
            tf.end_code(cx);
        } else {
            tf.push_size_rel_scale(tf.fixed_font_size_scale);
            tf.fixed.push();
            tf.inline_code.push();
            // A line break in the source shows as a space between its lines.
            let mut at = src.start;
            for (i, line) in spelled.split('\n').enumerate() {
                if i > 0 {
                    tf.draw_text(cx, " ");
                }
                draw_mapped(cx, tf, host, source, line, at..at + line.len());
                at += line.len() + 1;
            }
            tf.font_sizes.pop();
            tf.fixed.pop();
            tf.inline_code.pop();
        }
        return;
    }
    let tip = if math.use_widget { math_tip(math.checks, text, math.pass) } else { None };
    if math.use_widget && tip.is_none() {
        let entry_id = tf.new_counted_id();
        let template = if display { id!(display_math) } else { id!(inline_math) };
        let hosted = host.is_some();
        // A heading's formula is as large as its text.
        let base = tf.font_size;
        let scale = if base > 0.0 { tf.font_sizes.last().map_or(1.0, |size| size / base) } else { 1.0 };
        tf.item_with(cx, entry_id, template, |cx, item, tf| {
            if let Some(mut view) = item.borrow_mut::<crate::math_view::MathView>() {
                view.set_text_scale(cx, scale as f64);
            }
            item.set_text(cx, text);
            item.draw_all_unscoped(cx);
            // For a host the formula is one object: a caret stands before
            // and after it, a press finds it and a selection covers it.
            if hosted {
                tf.track_object(cx, item.area().rect(cx));
            }
        });
        // The space behind a formula that starts a line is content.
        if !display {
            tf.first_thing_on_a_line = false;
        }
    } else if display {
        tf.begin_code(cx);
        tf.fixed.push();
        tf.draw_text(cx, text);
        tf.fixed.pop();
        tf.end_code(cx);
    } else {
        tf.push_size_rel_scale(tf.fixed_font_size_scale);
        tf.fixed.push();
        tf.inline_code.push();
        tf.draw_text(cx, text);
        tf.font_sizes.pop();
        tf.fixed.pop();
        tf.inline_code.pop();
    }
    if let Some(tip) = tip {
        math.tips.push((flat_start..tf.text_len(), tip));
    }
    if let Some(host) = host.as_deref_mut() {
        host.piece(src, flat_start..tf.text_len(), false);
    }
}

/// Reuse each formula's check and keep it alive for this draw pass.
fn math_tip(
    checks: &mut HashMap<String, (Option<Arc<str>>, u64)>,
    text: &str,
    pass: u64,
) -> Option<Arc<str>> {
    if let Some((tip, used)) = checks.get_mut(text) {
        *used = pass;
        return tip.clone();
    }
    let unknown = unknown_math_commands(text);
    let tip = if unknown.is_empty() {
        None
    } else {
        let noun = if unknown.len() == 1 {
            "command"
        } else {
            "commands"
        };
        Some(Arc::<str>::from(format!(
            "Not typeset: unknown {} \\{}",
            noun,
            unknown.join(", \\")
        )))
    };
    checks.insert(text.to_string(), (tip.clone(), pass));
    tip
}

impl Markdown {
    /// The folders local image sources are read from: a document's own folder and the root its
    /// pictures lie inside. New folders load the images again from there.
    pub fn set_picture_dirs(&mut self, cx: &mut Cx, dirs: Option<&PictureDirs>) {
        if self.picture_dirs.as_ref() != dirs {
            self.picture_dirs = dirs.cloned();
            self.image_sources.clear();
            self.redraw(cx);
        }
    }

    /// Sets the owner's policy for pictures named by the body.
    pub fn set_image_resolver(&mut self, cx: &mut Cx, resolver: Option<ImageResolver>) {
        if match (&self.image_resolver, &resolver) {
            (Some(old), Some(new)) => Arc::ptr_eq(old, new),
            (None, None) => true,
            _ => false,
        } {
            return;
        }
        self.image_resolver = resolver;
        self.image_requests.clear();
        self.image_sources.clear();
        self.redraw(cx);
    }

    fn process_markdown_doc(&mut self, cx: &mut Cx2d) {
        let body = std::mem::take(&mut self.body);
        let events = self.events.take().unwrap_or_else(|| {
            Parser::new_ext(
                body.as_ref(),
                Options::ENABLE_TABLES | Options::ENABLE_MATH | Options::ENABLE_STRIKETHROUGH,
            )
            .into_offset_iter()
            .map(|(event, range)| (event.into_static(), range))
            .collect()
        });
        self.walk_events(cx, body.as_ref(), events.iter().map(|(event, range)| (event, range.clone())), None);
        self.body = body;
        self.events = Some(events);
    }

    /// Draws markdown events the host parsed from `source` instead of the
    /// widget's own `body`, with its hooks: the renderer of an editor that
    /// draws a document in parts. Draws as `draw_walk` does.
    pub fn draw_events<'e>(
        &mut self,
        cx: &mut Cx2d,
        walk: Walk,
        source: &str,
        events: impl IntoIterator<Item = (impl Borrow<MdEvent<'e>>, Range<usize>)>,
        host: &mut MarkdownHost<'_>,
    ) {
        self.images_drawn.clear();
        self.math_pass = self.math_pass.wrapping_add(1);
        self.math_tips.clear();
        self.begin(cx, walk);
        self.walk_events(cx, source, events, Some(host));
        self.end(cx);
        let drawn = &self.images_drawn;
        self.image_requests.retain(|uid, _| drawn.contains(uid));
        let pass = self.math_pass;
        self.math_checks.retain(|_, (_, used)| *used == pass);
    }

    fn walk_events<'e>(
        &mut self,
        cx: &mut Cx2d,
        source: &str,
        events: impl IntoIterator<Item = (impl Borrow<MdEvent<'e>>, Range<usize>)>,
        mut host: Option<&mut MarkdownHost<'_>>,
    ) {
        let tf = &mut self.text_flow;
        // Track state for nested formatting
        let list_stack = &mut self.list_stack;
        list_stack.clear();
        let mut is_first_block = !host.as_ref().is_some_and(|host| host.follows_block);
        // Right after a list item's marker: the item's first paragraph (a
        // loose list wraps its text in one) stays on the marker's line.
        let mut at_item_start = false;
        // Per-column alignments for the current table, and the current cell's
        // column index within its row. Both are reset when a new table starts.
        let table_alignments = &mut self.table_alignments;
        table_alignments.clear();
        let mut table_cell_index: usize = 0;
        // Nesting depth inside `![alt](src)`, and whether the image is drawn,
        // in which case its alt text is not; until it loads (or when it
        // cannot) the alt text stands in for it.
        let mut image_depth: usize = 0;
        let mut images_seen: usize = 0;
        let mut image_drawn = false;
        // Where the flow's text stood when the open image started: the image
        // (or its alt text) is one object for its whole source.
        let mut image_flat_start = 0;
        // What the open inline link pushed: (a colour, an underline).
        let mut inline_link: Option<bool> = None;
        // A host's hooks see more of the source than the plain widget draws.
        let hosted = host.is_some();
        let highlight = host.as_deref().and_then(|host| host.highlight);
        // A highlighted code block's language and text events, drawn at its end.
        let mut code_language = String::new();
        let mut code_runs: Vec<(Range<usize>, String)> = Vec::new();
        let mut buffering_code = false;
        // The flow's text length where each open block started, to tell an
        // empty block a caret anchor goes in.
        let mut block_text_starts: Vec<usize> = Vec::new();

        for (event, range) in events {
            let event = event.borrow();
            if image_drawn {
                match event {
                    MdEvent::Start(Tag::Image { .. }) => { image_depth += 1; continue; }
                    MdEvent::End(TagEnd::Image) if image_depth > 1 => { image_depth -= 1; continue; }
                    MdEvent::End(TagEnd::Image) => {}
                    _ => continue,
                }
            }
            // Only the event right after a marker is at the item's start.
            let after_marker = std::mem::take(&mut at_item_start);
            // A block that drew nothing gets the caret places inside it.
            let opens_block = hosted
                && matches!(
                    event,
                    MdEvent::Start(Tag::Paragraph | Tag::Heading { .. } | Tag::Item | Tag::TableCell)
                );
            // An empty table cell holds a caret place for a host, standing for
            // the place typing would fill (after the space past its pipe), so
            // a caret stands in it and a click lands in it. A cell a short row
            // leaves out has no source and holds none.
            if let (Some(host), MdEvent::End(TagEnd::TableCell)) = (host.as_deref_mut(), event) {
                let started = block_text_starts.last().copied().unwrap_or(0);
                let missing = range.is_empty() && (range.start == 0 || source.as_bytes()[range.start - 1] == b'\n');
                if tf.text_len() == started && !missing {
                    let at = range.start + usize::from(source[range.clone()].starts_with(' '));
                    let flat = tf.text_len();
                    tf.draw_caret_place(cx);
                    host.piece(at..at, flat..tf.text_len(), false);
                }
            }
            if let (
                Some(host),
                MdEvent::End(TagEnd::Paragraph | TagEnd::Heading(_) | TagEnd::Item | TagEnd::TableCell),
            ) = (host.as_deref_mut(), event)
            {
                let started = block_text_starts.pop().unwrap_or(0);
                if tf.text_len() == started {
                    let mut place = None;
                    for (at, found) in &mut host.anchors {
                        if found.is_none() && range.start <= *at && *at <= range.end {
                            *found = Some(*place.get_or_insert_with(|| tf.draw_caret_anchor(cx)));
                        }
                    }
                }
            }
            match event {
                MdEvent::Start(Tag::Heading { level, .. }) => {
                    if !is_first_block {
                        tf.new_line_collapsed_with_spacing(cx, self.paragraph_spacing);
                    }
                    is_first_block = false;
                    let heading_base = self.heading_base_scale;
                    let scale = match level {
                        HeadingLevel::H1 => heading_base,
                        HeadingLevel::H2 => heading_base * 0.75,
                        HeadingLevel::H3 => heading_base * 0.58,
                        HeadingLevel::H4 => heading_base * 0.5,
                        HeadingLevel::H5 => heading_base * 0.42,
                        HeadingLevel::H6 => heading_base * 0.33,
                    };
                    tf.push_size_abs_scale(scale);
                    tf.bold.push();
                }
                MdEvent::End(TagEnd::Heading(_level)) => {
                    tf.bold.pop();
                    tf.font_sizes.pop();
                    tf.new_line_collapsed(cx);
                }
                MdEvent::Start(Tag::Paragraph) => {
                    if !is_first_block && !after_marker {
                        tf.new_line_collapsed_with_spacing(cx, self.paragraph_spacing);
                    }
                    is_first_block = false;
                }
                MdEvent::End(TagEnd::Paragraph) => {
                    // No special handling needed, turtle position is managed by content/following blocks
                }
                MdEvent::Start(Tag::BlockQuote(_)) => {
                    if !is_first_block {
                        tf.new_line_collapsed_with_spacing(cx, self.paragraph_spacing);
                    }
                    tf.begin_quote(cx);
                    // The quote's first block starts at the top of its box,
                    // with no paragraph spacing above it.
                    is_first_block = true;
                }
                MdEvent::End(TagEnd::BlockQuote(_quote_kind)) => {
                    tf.end_quote(cx);
                    is_first_block = false;
                }
                MdEvent::Start(Tag::List(first_number)) => {
                    // Items cut from a longer list count on from where the
                    // host says that list is.
                    let first_number = match (list_stack.is_empty(), host.as_deref()) {
                        (true, Some(MarkdownHost { list_start: Some(start), .. })) if first_number.is_some() => {
                            Some(*start)
                        }
                        _ => *first_number,
                    };
                    list_stack.push(ListState {
                        start_number: first_number,
                        current_number: first_number.unwrap_or(1),
                    });
                }
                MdEvent::End(TagEnd::List(_is_ordered)) => {
                    list_stack.pop();
                }
                MdEvent::Start(Tag::Item) => {
                    if !is_first_block {
                        tf.new_line_collapsed(cx);
                    }
                    is_first_block = false;
                    let marker: CompactStr = match list_stack.last_mut() {
                        // Ordered list - use and increment the counter
                        Some(state) if state.start_number.is_some() => {
                            let num = state.current_number;
                            state.current_number += 1;
                            format_args!("{num}.").into()
                        }
                        // Unordered list - use bullet
                        _ => "•".into(),
                    };
                    tf.begin_list_item(cx, &marker, 2.5);
                    at_item_start = true;
                }
                MdEvent::End(TagEnd::Item) => {
                    tf.end_list_item(cx);
                }
                MdEvent::Start(Tag::Emphasis) => {
                    tf.italic.push();
                }
                MdEvent::End(TagEnd::Emphasis) => {
                    tf.italic.pop();
                }
                MdEvent::Start(Tag::Strong) => {
                    tf.bold.push();
                }
                MdEvent::End(TagEnd::Strong) => {
                    tf.bold.pop();
                }
                MdEvent::Start(Tag::Strikethrough) => {
                    tf.strikethrough.push();
                }
                MdEvent::End(TagEnd::Strikethrough) => {
                    tf.strikethrough.pop();
                }
                MdEvent::Start(Tag::Link { dest_url, .. }) if self.inline_links => {
                    tf.font_colors.push(self.link_color);
                    let hovered = self.hovered_link.as_deref() == Some(dest_url.as_ref());
                    if hovered {
                        tf.underline.push();
                    }
                    inline_link = Some(hovered);
                }
                MdEvent::End(TagEnd::Link) if inline_link.is_some() => {
                    tf.font_colors.pop();
                    if inline_link.take() == Some(true) {
                        tf.underline.pop();
                    }
                }
                MdEvent::Start(Tag::Link { dest_url, .. }) => {
                    let item = tf.item_counted(cx, id!(link));
                    item.as_markdown_link().set_href(&dest_url);
                    item.draw_all_unscoped(cx);
                }
                MdEvent::End(TagEnd::Link) => {
                    // Link handling is done in Start event
                }
                MdEvent::Start(Tag::Image { dest_url, .. }) => {
                    image_depth += 1;
                    if image_depth == 1 {
                        image_flat_start = tf.text_len();
                        let source = resolved_image(&mut self.image_sources, images_seen, &dest_url, self.picture_dirs.as_ref(), self.image_resolver.as_ref());
                        images_seen += 1;
                        image_drawn = match source {
                            None => {
                                let item = tf.item_counted(cx, id!(image_unavailable));
                                if let Some(mut label) = item.borrow_mut::<crate::label::Label>() {
                                    label.draw_text.color = muted(tf.font_color);
                                    label.draw_text.text_style.font_size = tf.font_size;
                                }
                                item.draw_all_unscoped(cx);
                                tf.track_object(cx, item.area().rect(cx));
                                true
                            }
                            Some(source) if image_allowed(cx, source, self.load_http_images) => {
                                let supplied = host.as_deref().and_then(|host| {
                                    let dest = dest_url.as_ref();
                                    if let Some(texture) = host.pictures.and_then(|p| p.get(dest)) {
                                        return Some(texture.as_ref().map(SuppliedPicture::Raster));
                                    }
                                    host.svg_pictures.and_then(|p| p.get(dest))
                                        .map(|bytes| bytes.as_ref().map(SuppliedPicture::Svg))
                                });
                                draw_inline_image(cx, tf, &mut self.image_requests, &mut self.images_drawn, source, supplied)
                            }
                            Some(_) => false,
                        };
                    }
                }
                MdEvent::End(TagEnd::Image) => {
                    image_depth = image_depth.saturating_sub(1);
                    if image_depth == 0 {
                        image_drawn = false;
                        if let Some(host) = host.as_deref_mut() {
                            host.piece(range, image_flat_start..tf.text_len(), false);
                        }
                    }
                }
                MdEvent::Start(Tag::CodeBlock(kind)) => {
                    if !is_first_block {
                        tf.new_line_collapsed_with_spacing(cx, self.pre_code_spacing);
                    }
                    is_first_block = false;
                    // Check if this is a runsplash block
                    let is_runsplash = matches!(kind, CodeBlockKind::Fenced(lang) if lang.as_ref() == "runsplash");
                    if is_runsplash {
                        self.in_splash_block = true;
                        self.splash_block_string.clear();
                    } else if self.use_code_block_widget {
                        self.in_code_block = true;
                        self.code_block_string.clear();
                    } else {
                        tf.push_size_rel_scale(tf.fixed_font_size_scale);
                        tf.fixed.push();
                        tf.begin_code(cx);
                        if highlight.is_some() {
                            buffering_code = true;
                            code_runs.clear();
                            code_language.clear();
                            if let CodeBlockKind::Fenced(info) = kind {
                                code_language.push_str(info.split_whitespace().next().unwrap_or(""));
                            }
                        }
                    }
                }
                MdEvent::End(TagEnd::CodeBlock) => {
                    if self.in_splash_block {
                        self.in_splash_block = false;
                        let entry_id = tf.new_counted_id();
                        let sbs = &self.splash_block_string;

                        // Draw the splash block using the $splash_block template
                        tf.item_with(cx, entry_id, id!(splash_block), |cx, item, _tf| {
                            item.widget(cx, ids!(splash_view)).set_text(cx, sbs);
                            item.draw_all_unscoped(cx);
                        });
                    } else if self.in_code_block {
                        self.in_code_block = false;
                        let entry_id = tf.new_counted_id();
                        let cbs = &self.code_block_string;

                        // Draw the code block and capture the CodeView widget ref
                        let mut code_view_ref = WidgetRef::empty();
                        tf.item_with(cx, entry_id, id!(code_block), |cx, item, _tf| {
                            item.widget(cx, ids!(code_view)).set_text(cx, cbs);
                            item.draw_all_unscoped(cx);
                            code_view_ref = item.widget(cx, ids!(code_view));
                        });

                        // Register the code view widget for cross-child selection
                        // (its area will be queried at event time, not draw time)
                        tf.push_widget_text_for_selection(code_view_ref, &self.code_block_string);
                    } else {
                        if buffering_code {
                            buffering_code = false;
                            if let Some(highlight) = highlight {
                                draw_highlighted_code(
                                    cx,
                                    tf,
                                    &mut host,
                                    source,
                                    highlight,
                                    &code_language,
                                    &code_runs,
                                );
                            }
                        }
                        tf.font_sizes.pop();
                        tf.fixed.pop();
                        tf.end_code(cx);
                    }
                }
                // Inline code
                MdEvent::Code(text) => {
                    tf.push_size_rel_scale(tf.fixed_font_size_scale);
                    tf.fixed.push();
                    tf.inline_code.push();
                    if host.is_some() {
                        // The content sits inside the backtick runs (and one
                        // space of padding on each side when both are there).
                        let span = source.get(range.clone()).unwrap_or("");
                        let ticks = span.bytes().take_while(|&b| b == b'`').count();
                        let pad = span.len().saturating_sub(ticks * 2).saturating_sub(text.len()) / 2;
                        let start = range.start + ticks + pad;
                        draw_mapped(cx, tf, &mut host, source, &text, start..start + text.len());
                    } else {
                        tf.draw_text(cx, &text);
                    }
                    tf.font_sizes.pop();
                    tf.fixed.pop();
                    tf.inline_code.pop();
                }
                // Inline math ($...$)
                MdEvent::InlineMath(text) => {
                    let math = MathChecks { use_widget: self.use_math_widget, checks: &mut self.math_checks, pass: self.math_pass, tips: &mut self.math_tips };
                    draw_formula(cx, tf, &mut host, source, &text, range, false, math);
                }
                // Display math ($$...$$)
                MdEvent::DisplayMath(text) => {
                    if !is_first_block {
                        tf.new_line_collapsed_with_spacing(cx, self.paragraph_spacing);
                    }
                    is_first_block = false;
                    let math = MathChecks { use_widget: self.use_math_widget, checks: &mut self.math_checks, pass: self.math_pass, tips: &mut self.math_tips };
                    draw_formula(cx, tf, &mut host, source, &text, range, true, math);
                }
                // The alt text of an image that is not drawn stands in for
                // the image: one object, recorded at the image's end.
                MdEvent::Text(text) if image_depth > 0 => {
                    tf.draw_text(cx, text.trim_end_matches("\n"));
                }
                MdEvent::Text(text) => {
                    if self.in_splash_block {
                        self.splash_block_string.push_str(text);
                    } else if self.in_code_block {
                        self.code_block_string.push_str(text);
                    } else if buffering_code {
                        code_runs.push((range, text.to_string()));
                    } else if host.is_some() {
                        draw_mapped(cx, tf, &mut host, source, text.trim_end_matches("\n"), range);
                    } else {
                        tf.draw_text(cx, &text.trim_end_matches("\n"));
                    }
                }
                MdEvent::SoftBreak => {
                    if self.in_splash_block {
                        self.splash_block_string.push('\n');
                    } else if self.in_code_block {
                        self.code_block_string.push('\n');
                    } else {
                        let flat_start = tf.text_len();
                        tf.draw_text(cx, " ");
                        if let Some(host) = host.as_deref_mut() {
                            host.piece(range, flat_start..tf.text_len(), false);
                        }
                    }
                }
                MdEvent::HardBreak => {
                    if self.in_splash_block {
                        self.splash_block_string.push('\n');
                    } else if self.in_code_block {
                        self.code_block_string.push('\n');
                    } else {
                        let flat_start = tf.text_len();
                        tf.new_line_collapsed(cx);
                        if let Some(host) = host.as_deref_mut() {
                            host.piece(range, flat_start..tf.text_len(), false);
                        }
                    }
                }
                MdEvent::Rule => {
                    if !is_first_block {
                        tf.new_line_collapsed_with_spacing(cx, self.paragraph_spacing);
                    }
                    is_first_block = false;
                    tf.sep(cx);
                    tf.new_line_collapsed_with_spacing(cx, self.paragraph_spacing);
                }
                MdEvent::TaskListMarker(checked) => {
                    if host.is_some() {
                        // A ballot box the flow's fonts all have: the marker
                        // as written, in the code face.
                        let flat_start = tf.text_len();
                        tf.fixed.push();
                        tf.font_colors.push(muted(tf.font_color));
                        tf.draw_text(cx, if *checked { "[x] " } else { "[ ] " });
                        tf.font_colors.pop();
                        tf.fixed.pop();
                        if let Some(host) = host.as_deref_mut() {
                            host.piece(range, flat_start..tf.text_len(), false);
                        }
                    }
                }
                MdEvent::FootnoteReference(label) => {
                    if let Some(host) = host.as_deref_mut() {
                        let number = host
                            .footnote_number
                            .and_then(|number| number(&label))
                            .map(|number| number.to_string())
                            .unwrap_or_else(|| label.to_string());
                        let flat_start = tf.text_len();
                        tf.push_size_rel_scale(0.7);
                        tf.y_shift_scales.push(-0.2);
                        tf.font_colors.push(self.link_color);
                        tf.draw_text(cx, &number);
                        tf.font_colors.pop();
                        tf.y_shift_scales.pop();
                        tf.font_sizes.pop();
                        host.piece(range, flat_start..tf.text_len(), false);
                    }
                }
                MdEvent::Start(Tag::FootnoteDefinition(label)) if hosted => {
                    if !is_first_block {
                        tf.new_line_collapsed_with_spacing(cx, self.paragraph_spacing);
                    }
                    is_first_block = false;
                    let number = host
                        .as_deref()
                        .and_then(|host| host.footnote_number)
                        .and_then(|number| number(&label))
                        .map(|number| number.to_string())
                        .unwrap_or_else(|| label.to_string());
                    tf.push_size_rel_scale(0.7);
                    tf.y_shift_scales.push(-0.2);
                    tf.font_colors.push(muted(tf.font_color));
                    tf.draw_text(cx, &format!("{number} "));
                    tf.font_colors.pop();
                    tf.y_shift_scales.pop();
                    tf.font_sizes.pop();
                }
                MdEvent::Start(Tag::HtmlBlock) if hosted => {
                    if !is_first_block {
                        tf.new_line_collapsed_with_spacing(cx, self.paragraph_spacing);
                    }
                    is_first_block = false;
                }
                // Source the renderer has no drawing for shows as itself, muted.
                MdEvent::Html(text) if hosted => {
                    tf.font_colors.push(muted(tf.font_color));
                    let line = text.trim_end_matches('\n');
                    draw_mapped(cx, tf, &mut host, source, line, range.start..range.start + line.len());
                    tf.font_colors.pop();
                    if line.len() < text.len() {
                        let flat_start = tf.text_len();
                        tf.new_line_collapsed(cx);
                        if let Some(host) = host.as_deref_mut() {
                            let at = range.start + line.len();
                            host.piece(at..at + 1, flat_start..tf.text_len(), true);
                        }
                    }
                }
                MdEvent::Start(Tag::Table(alignments)) => {
                    if !is_first_block {
                        tf.new_line_collapsed_with_spacing(cx, self.paragraph_spacing);
                    }
                    is_first_block = false;
                    tf.begin_table(cx, alignments.len());
                    table_alignments.clone_from(alignments);
                    table_cell_index = 0;
                }
                MdEvent::End(TagEnd::Table) => {
                    tf.end_table(cx);
                    tf.new_line_collapsed_with_spacing(cx, self.paragraph_spacing);
                    table_alignments.clear();
                    table_cell_index = 0;
                }
                MdEvent::Start(Tag::TableHead) => {
                    tf.begin_table_header_row(cx);
                    table_cell_index = 0;
                }
                MdEvent::End(TagEnd::TableHead) => {
                    tf.end_table_row(cx);
                    tf.in_table_header = false;
                }
                MdEvent::Start(Tag::TableRow) => {
                    tf.begin_table_row(cx);
                    table_cell_index = 0;
                }
                MdEvent::End(TagEnd::TableRow) => {
                    tf.end_table_row(cx);
                }
                MdEvent::Start(Tag::TableCell) => {
                    let align_x = table_alignments
                        .get(table_cell_index)
                        .map(alignment_to_x)
                        .unwrap_or(0.0);
                    tf.begin_table_cell(cx, align_x);
                    if tf.in_table_header {
                        tf.bold.push();
                    }
                }
                MdEvent::End(TagEnd::TableCell) => {
                    if tf.in_table_header {
                        tf.bold.pop();
                    }
                    tf.end_table_cell(cx);
                    table_cell_index += 1;
                }
                MdEvent::InlineHtml(text) => {
                    // Support a handful of inline HTML tags that have no
                    // CommonMark equivalent. Anything not matched is ignored,
                    // matching the pre-existing behavior; a host sees it.
                    let tag = text.trim();
                    match ["<sub>", "</sub>", "<sup>", "</sup>"].into_iter().find(|known| tag.eq_ignore_ascii_case(known)) {
                        Some("<sub>") => {
                            tf.push_size_rel_scale(0.7);
                            tf.y_shift_scales.push(0.55);
                        }
                        Some("</sub>") => {
                            tf.font_sizes.pop();
                            tf.y_shift_scales.pop();
                        }
                        Some("<sup>") => {
                            tf.push_size_rel_scale(0.7);
                            tf.y_shift_scales.push(-0.2);
                        }
                        Some("</sup>") => {
                            tf.font_sizes.pop();
                            tf.y_shift_scales.pop();
                        }
                        _ if hosted => {
                            tf.font_colors.push(muted(tf.font_color));
                            draw_mapped(cx, tf, &mut host, source, &text, range);
                            tf.font_colors.pop();
                        }
                        _ => {}
                    }
                }
                _ => {} // Unimplemented or unnecessary events
            }
            // Counted after the block's own marker (a list bullet) is drawn.
            if opens_block {
                block_text_starts.push(tf.text_len());
            }
        }
        self.image_sources.truncate(images_seen);
        // Caret places in no empty block: a blank line after the last block.
        if let Some(host) = host.as_deref_mut() {
            if host.anchors.iter().any(|(_, rect)| rect.is_none()) {
                if !is_first_block {
                    tf.new_line_collapsed_with_spacing(cx, self.paragraph_spacing);
                }
                let place = tf.draw_caret_anchor(cx);
                for (_, rect) in &mut host.anchors {
                    rect.get_or_insert(place);
                }
            }
        }
    }
}

/// Draws a code block's text runs in the colours `highlight` gives them,
/// recording what was drawn. The block is highlighted as one text (its runs
/// in order), so a lexer sees every line of it. A run never ends in a line
/// break (the flow trims those): a colour change right after one moves
/// before it.
fn draw_highlighted_code(
    cx: &mut Cx2d,
    tf: &mut TextFlow,
    host: &mut Option<&mut MarkdownHost<'_>>,
    source: &str,
    highlight: &dyn CodeHighlight,
    language: &str,
    runs: &[(Range<usize>, String)],
) {
    let whole: std::borrow::Cow<str> = match runs {
        [(_, text)] => text.as_str().into(),
        _ => runs.iter().map(|(_, text)| text.as_str()).collect::<String>().into(),
    };
    let mut block_spans = Vec::new();
    highlight.highlight(language, &whole, &mut block_spans);
    let mut spans: Vec<(Range<usize>, Vec4f)> = Vec::new();
    let mut base = 0;
    for (src, text) in runs {
        let end = base + text.len();
        spans.clear();
        spans.extend(
            block_spans
                .iter()
                .filter(|(range, _)| range.start < end && range.end > base)
                .map(|(range, color)| (range.start.max(base) - base..range.end.min(end) - base, *color)),
        );
        base = end;
        // Cut points: every span edge, moved off the end of a line break.
        let mut cuts: Vec<usize> = spans
            .iter()
            .flat_map(|(range, _)| [range.start, range.end])
            .filter(|&at| at > 0 && at < text.len())
            .map(|at| if text.as_bytes()[at - 1] == b'\n' { at - 1 } else { at })
            .filter(|&at| at > 0)
            .collect();
        cuts.push(0);
        cuts.push(text.len());
        cuts.sort_unstable();
        cuts.dedup();
        for pair in cuts.windows(2) {
            let (from, to) = (pair[0], pair[1]);
            // A run's colour is its first character's, a leading line break aside.
            let probe = if text[from..to].starts_with('\n') { from + 1 } else { from };
            let color = spans
                .iter()
                .find(|(range, _)| range.start <= probe && probe < range.end)
                .map(|(_, color)| *color);
            if let Some(color) = color {
                tf.font_colors.push(color);
            }
            let run = &text[from..to];
            let run = if to == text.len() { run.trim_end_matches('\n') } else { run };
            draw_mapped(cx, tf, host, source, run, src.start + from..src.start + to);
            if color.is_some() {
                tf.font_colors.pop();
            }
        }
    }
}

enum SuppliedPicture<'a> {
    Raster(&'a Texture),
    Svg(&'a Arc<Vec<u8>>),
}

/// Draws the inline image for `src`, requesting its load the first time its
/// widget sees that source, or as `supplied` by the host (`Some(None)`: it
/// did not load). True when the picture was drawn; false while it loads, or
/// when it cannot load, and the caller draws the alt text instead.
fn draw_inline_image(
    cx: &mut Cx2d,
    tf: &mut TextFlow,
    requests: &mut HashMap<WidgetUid, (String, Option<PathBuf>)>,
    drawn: &mut Vec<WidgetUid>,
    source: &ImageSource,
    supplied: Option<Option<SuppliedPicture<'_>>>,
) -> bool {
    let entry_id = tf.new_counted_id();
    let item = tf.item(cx, entry_id, id!(inline_image));
    let uid = item.widget_uid();
    drawn.push(uid);
    let image = item.as_image();
    let src = match source {
        ImageSource::File(path) | ImageSource::FileIn { path, .. } => path.to_string_lossy(),
        ImageSource::Http(url) | ImageSource::Data(url) => url.as_str().into(),
        // The owner's short name stands for the bytes: a draw compares it, and copies nothing else.
        ImageSource::Bytes { key, .. } => key.as_str().into(),
    };
    match supplied {
        Some(None) => return false,
        Some(Some(SuppliedPicture::Raster(texture))) => {
            requests.remove(&uid);
            image.set_texture(cx, Some(texture.clone()));
        }
        Some(Some(SuppliedPicture::Svg(bytes))) => {
            requests.remove(&uid);
            if image.load_svg_from_data(cx, bytes).is_err() {
                return false;
            }
        }
        None => {
            if requests.get(&uid).map(|(requested, _)| requested.as_str()) != Some(src.as_ref()) {
                image.set_texture(cx, None);
                let key = request_inline_image(cx, &image, source);
                requests.insert(uid, (src.into_owned(), key));
            }
        }
    }
    let Some((width, height)) = image.size_in_pixels(cx) else {
        return false;
    };
    if width == 0 || height == 0 {
        return false;
    }
    // A texel is a point, as for a CSS pixel; wider than the text column it
    // scales down to fit.
    let (width, height) = (width as f64, height as f64);
    let max_width = cx.turtle().inner_width();
    let scale = if max_width.is_finite() && max_width > 0.0 && width > max_width {
        max_width / width
    } else {
        1.0
    };
    item.draw_walk_all(
        cx,
        &mut Scope::empty(),
        Walk::fixed(width * scale, height * scale),
    );
    // The picture is one object in the flow's text: a caret stands before
    // and after it, and a selection over it covers it.
    tf.track_object(cx, item.area().rect(cx));
    true
}

/// Where a picture a Markdown body names loads from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImageSource {
    /// An owner's file, read where it is, on a worker. An absolute path; a relative one shows as
    /// unavailable.
    File(PathBuf),
    /// A file read on a worker only if it stays inside `root` with every link below the root
    /// followed. The default policy's only local result; an owner may answer it too.
    FileIn { path: PathBuf, root: PathBuf },
    /// An HTTP or HTTPS URL fetched when the document and VM permit it.
    Http(String),
    /// A data URL decoded from the body's own text.
    Data(String),
    /// Bytes the owner already holds, under a short `key` that names them: two answers with one
    /// key are one picture. A draw compares the key and shares the bytes; nothing is encoded.
    Bytes { key: String, bytes: Arc<[u8]> },
}

impl ImageSource {
    /// The local path of a `File` or `FileIn`.
    pub fn file_path(&self) -> Option<&Path> {
        match self {
            Self::File(path) | Self::FileIn { path, .. } => Some(path),
            Self::Http(_) | Self::Data(_) | Self::Bytes { .. } => None,
        }
    }
}

/// Resolves a parsed image destination on behalf of the document owner.
/// Returning `None` displays an unavailable picture. Print workers share the resolver.
/// A `File` answer is an absolute path, trusted for where it is; a relative one shows as
/// unavailable. A `FileIn` answer is read only inside its root, with links followed.
pub type ImageResolver = Arc<dyn Fn(&str) -> Option<ImageSource> + Send + Sync>;

/// Whether the written path starts with two slashes or backslashes in any combination.
pub fn is_network_path(path: &str) -> bool {
    matches!(path.as_bytes(), [b'/' | b'\\', b'/' | b'\\', ..])
}

/// Whether the resolved path names a device, a system directory or an automounter.
pub fn is_device_path(path: &Path) -> bool {
    #[cfg(windows)]
    if path.components().any(|c| matches!(c, Component::Normal(name)
        if makepad_core_util::file_name::windows_device_name(&name.to_string_lossy())))
    {
        return true;
    }
    // These folders are special only on Unix. On Windows `C:\dev` is an ordinary
    // folder; its devices are the names above and the `\\.\` and `\\?\` forms,
    // which the network rule refuses.
    if !cfg!(unix) {
        return false;
    }
    let mut parts = path.components();
    if parts.next() != Some(Component::RootDir) {
        return false;
    }
    let Some(Component::Normal(first)) = parts.next() else { return false };
    ["dev", "proc", "sys", "net", "Network"].iter().any(|dir| {
        if cfg!(target_os = "macos") {
            first.eq_ignore_ascii_case(dir)
        } else {
            first == *dir
        }
    })
}

fn lexical_path(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir if result.file_name().is_some() => { result.pop(); }
            Component::ParentDir if result.has_root() => {}
            _ => result.push(part.as_os_str()),
        }
    }
    result
}

/// The folders a body's local pictures come from. A relative path joins `base`; every file
/// lies inside `root`, and a link below the root is followed only while it stays inside, checked
/// when the file is read. Both are absolute and lexical, and `root` is `base` or an ancestor of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PictureDirs {
    base: PathBuf,
    root: PathBuf,
}

impl PictureDirs {
    /// Pictures inside `base` only. `None` when `base` is not absolute.
    pub fn new(base: &Path) -> Option<Self> {
        if !base.is_absolute() {
            return None;
        }
        let base = lexical_path(base);
        Some(Self { root: base.clone(), base })
    }

    /// Pictures anywhere inside `root`, relative paths read from `base`. When `root` is not
    /// absolute, has no normal component (`/`, `C:\`), or is not `base` or an ancestor of it,
    /// this is `new(base)`.
    pub fn in_root(base: &Path, root: &Path) -> Option<Self> {
        let mut dirs = Self::new(base)?;
        if root.is_absolute() {
            let root = lexical_path(root);
            if root.components().any(|part| matches!(part, Component::Normal(_))) && dirs.base.starts_with(&root) {
                dirs.root = root;
            }
        }
        Some(dirs)
    }

    pub fn base(&self) -> &Path {
        &self.base
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

/// `path` as a file inside `dirs.root`, by its text; links below the root are checked when the
/// file is read, by `read_image_file_within`.
pub fn image_file_in(dirs: &PictureDirs, path: &Path) -> Option<PathBuf> {
    if path.as_os_str().is_empty() || is_network_path(&path.to_string_lossy()) {
        return None;
    }
    let joined = lexical_path(&dirs.base.join(path));
    let inside = joined.strip_prefix(&dirs.root).is_ok_and(|rest| {
        rest.components().next().is_some() && rest.components().all(|part| matches!(part, Component::Normal(_)))
    });
    // The joined path is checked too: on Unix a `\` under the root joins to `/\`, which reads
    // as a network prefix.
    if !inside || is_device_path(&joined) || is_network_path(&joined.to_string_lossy()) {
        return None;
    }
    Some(joined)
}

/// A body's local path under the default policy: relative, absolute and file-URL spellings all
/// read only inside the picture root. With no folders it never names a file.
fn body_image_file(path: &Path, dirs: Option<&PictureDirs>) -> Option<ImageSource> {
    let dirs = dirs?;
    let path = image_file_in(dirs, path)?;
    Some(ImageSource::FileIn { path, root: dirs.root().to_path_buf() })
}

/// An owner's file answer: absolute, no device or network path, trusted for where it is.
fn owner_image_file(path: &Path) -> Option<ImageSource> {
    if !path.is_absolute() || is_network_path(&path.to_string_lossy()) {
        return None;
    }
    let path = lexical_path(path);
    (!is_device_path(&path) && !is_network_path(&path.to_string_lossy())).then(|| ImageSource::File(path))
}

/// Resolves a destination under the default local-document policy.
pub fn default_image_source(src: &str, dirs: Option<&PictureDirs>) -> Option<ImageSource> {
    if let Some(len) = url_scheme_len(src) {
        let scheme = &src[..len];
        if scheme.eq_ignore_ascii_case("file") {
            return body_image_file(&file_url_to_path(&src[len + 1..])?, dirs);
        }
        if scheme.eq_ignore_ascii_case("data") {
            return Some(ImageSource::Data(src.to_owned()));
        }
        if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
            return Some(ImageSource::Http(src.to_owned()));
        }
        return None;
    }
    body_image_file(Path::new(src), dirs)
}

/// Resolves a destination under the owner's policy, or the default when none is installed.
pub fn image_source(src: &str, dirs: Option<&PictureDirs>, resolver: Option<&ImageResolver>) -> Option<ImageSource> {
    let Some(resolve) = resolver else { return default_image_source(src, dirs) };
    let source = resolve(src)?;
    if is_network_path(src) {
        return None;
    }
    match source {
        ImageSource::File(path) => owner_image_file(&path),
        ImageSource::FileIn { path, root } => {
            let dirs = PictureDirs::new(&root)?;
            let path = image_file_in(&dirs, &path)?;
            Some(ImageSource::FileIn { path, root: dirs.root().to_path_buf() })
        }
        source => Some(source),
    }
}

/// An image destination of the body and what it resolved to.
struct ResolvedImage {
    /// The destination, empty where `source` holds the same text (a URL) or an owner's resolver
    /// answered (it is asked at every draw: its answer may change).
    dest: String,
    source: Option<ImageSource>,
}

impl ResolvedImage {
    fn is_for(&self, dest: &str) -> bool {
        match &self.source {
            Some(ImageSource::Http(url) | ImageSource::Data(url)) => url == dest,
            _ => self.dest == dest,
        }
    }
}

/// [`image_source`] of the draw's image number `at`, from `resolved` when it is there.
fn resolved_image<'a>(resolved: &'a mut Vec<ResolvedImage>, at: usize, dest: &str, dirs: Option<&PictureDirs>, resolver: Option<&ImageResolver>) -> Option<&'a ImageSource> {
    if resolver.is_some() || !resolved.get(at).is_some_and(|known| known.is_for(dest)) {
        let source = image_source(dest, dirs, resolver);
        let held = resolver.is_some() || matches!(source, Some(ImageSource::Http(_) | ImageSource::Data(_)));
        resolved.truncate(at);
        resolved.push(ResolvedImage { dest: if held { String::new() } else { dest.to_owned() }, source });
    }
    resolved[at].source.as_ref()
}

/// Whether the current VM's grants permit this image to load.
pub fn image_allowed(cx: &Cx, source: &ImageSource, load_http: bool) -> bool {
    match source {
        ImageSource::Data(_) | ImageSource::Bytes { .. } => true,
        ImageSource::Http(_) => load_http && cx.script_data.std.has_grant(HostGrants::NETWORK),
        ImageSource::File(_) | ImageSource::FileIn { .. } => cx.script_data.std.has_grant(HostGrants::LOCAL_RESOURCES),
    }
}

/// Starts an authorized load and returns the cache key of any pending work.
fn request_inline_image(cx: &mut Cx, image: &ImageRef, source: &ImageSource) -> Option<PathBuf> {
    match source {
        ImageSource::Http(url) => {
            image.load_image_http_by_url_async(cx, url).ok()?;
            Some(PathBuf::from(url))
        }
        ImageSource::Data(url) => {
            let bytes = picture_bytes(source)?;
            if looks_like_svg(&bytes) {
                image.load_svg_from_data(cx, &bytes).ok()?;
                return None;
            }
            let key = PathBuf::from(format!("data:{:016x}", LiveId::from_str(url).0));
            image.load_image_from_data_async(cx, &key, Arc::new(bytes)).ok()?;
            Some(key)
        }
        ImageSource::Bytes { key, bytes } => {
            if looks_like_svg(bytes) {
                image.load_svg_from_data(cx, bytes).ok()?;
                return None;
            }
            let key = PathBuf::from(format!("bytes:{key}"));
            image.load_image_from_data_async(cx, &key, bytes.clone()).ok()?;
            Some(key)
        }
        ImageSource::File(path) | ImageSource::FileIn { path, .. } => {
            let root = match source {
                ImageSource::FileIn { root, .. } => Some(root.as_path()),
                _ => None,
            };
            if path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("svg")) {
                let svg = match root {
                    Some(root) => load_svg_file_in_background_within(cx, path, root),
                    None => load_svg_file_in_background(cx, path),
                };
                return match svg {
                    SvgFile::Reading => Some(path.clone()),
                    SvgFile::Ready(bytes) => {
                        image.load_svg_from_data(cx, &bytes).ok()?;
                        None
                    }
                    SvgFile::Failed => None,
                };
            }
            match root {
                Some(root) => image.load_image_file_in_background_within(cx, path, root).ok()?,
                None => image.load_image_file_in_background(cx, path).ok()?,
            }
            Some(path.clone())
        }
    }
}

/// Reads an authorized picture's bytes. Call it off the UI thread.
pub fn picture_bytes(source: &ImageSource) -> Option<Vec<u8>> {
    match source {
        ImageSource::File(path) => read_image_file(path).ok(),
        ImageSource::FileIn { path, root } => read_image_file_within(root, path).ok(),
        ImageSource::Data(url) => decode_data_url(url.split_once(':')?.1),
        ImageSource::Bytes { bytes, .. } => Some(bytes.to_vec()),
        ImageSource::Http(_) => None,
    }
}

/// The bytes of a `data:` URL, given what follows `data:`: base64 when the
/// media type ends in `;base64`, percent-encoded otherwise.
fn decode_data_url(data_url: &str) -> Option<Vec<u8>> {
    let (media_type, payload) = data_url.split_once(',')?;
    if media_type.ends_with(";base64") {
        let compact: Vec<u8> = payload
            .bytes()
            .filter(|byte| !byte.is_ascii_whitespace())
            .collect();
        return makepad_base64::base64_decode(&compact).ok();
    }
    let bytes = payload.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |byte: u8| (byte as char).to_digit(16);
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((high * 16 + low) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    Some(out)
}

/// Maps pulldown_cmark table-column alignment to `Layout::align.x`.
fn alignment_to_x(alignment: &Alignment) -> f64 {
    match alignment {
        Alignment::None | Alignment::Left => 0.0,
        Alignment::Center => 0.5,
        Alignment::Right => 1.0,
    }
}

impl MarkdownRef {
    pub fn set_text(&mut self, cx: &mut Cx, v: &str) {
        let Some(mut inner) = self.borrow_mut() else {
            return;
        };
        inner.set_text(cx, v)
    }

    /// Start streaming text animation with fade-in effect.
    pub fn start_streaming_animation(&self) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.text_flow.start_streaming_animation();
        }
    }

    /// Reset and start streaming animation (for reused widgets).
    pub fn reset_streaming_animation(&self) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.text_flow.reset_streaming_animation();
        }
    }

    /// Stop streaming animation (fade will complete naturally).
    pub fn stop_streaming_animation(&self) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.text_flow.stop_streaming_animation();
        }
    }

    /// Check if streaming animation is completely done.
    pub fn is_streaming_animation_done(&self) -> bool {
        if let Some(inner) = self.borrow() {
            inner.text_flow.is_streaming_animation_done()
        } else {
            true
        }
    }

    /// Reset all streaming animations (text fade).
    pub fn reset_all_streaming_animations(&self) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.text_flow.reset_all_streaming_animations();
        }
    }
}

#[derive(Script, ScriptHook, Widget)]
struct MarkdownLink {
    #[source]
    source: ScriptObjectRef,
    #[deref]
    link: LinkLabel,
    #[live]
    href: String,
}

impl WidgetMatchEvent for MarkdownLink {
    fn handle_actions(&mut self, cx: &mut Cx, actions: &Actions, _scope: &mut Scope) {
        // A restricted Splash must not hand its URLs to the host, which may open them.
        let Some(modifiers) = self.link.clicked_modifiers(actions) else {
            return;
        };
        if cx.script_data.std.has_grant(HostGrants::OPEN_URL) {
            cx.widget_action(
                self.widget_uid(),
                MarkdownAction::LinkNavigated {
                    url: self.href.clone(),
                    modifiers,
                },
            );
        }
    }
}

impl Widget for MarkdownLink {
    fn semantics(&self, cx: &Cx, node: &mut a11y_tree::Node) {
        let _ = cx;
        node.role = a11y_tree::Role::Link;
        makepad_platform::a11y::set_string(&mut node.name, &self.text());
        node.states = a11y_tree::States::FOCUSABLE;
        node.states
            .set(a11y_tree::States::DISABLED, self.disabled(cx));
        node.actions = a11y_tree::Actions::FOCUS | a11y_tree::Actions::PRESS;
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        self.link.handle_event(cx, event, scope);
        self.widget_match_event(cx, event, scope)
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        self.link.draw_walk(cx, scope, walk)
    }

    fn text(&self) -> String {
        self.link.text()
    }

    fn set_text(&mut self, cx: &mut Cx, v: &str) {
        self.link.set_text(cx, v);
    }
}

impl MarkdownRef {
    /// Underline the inline link (`inline_links`) whose url is `url`.
    pub fn set_hovered_link(&self, cx: &mut Cx, url: Option<&str>) {
        let Some(mut inner) = self.borrow_mut() else { return };
        if inner.hovered_link.as_deref() != url {
            inner.hovered_link = url.map(str::to_string);
            inner.redraw(cx);
        }
    }
}

impl MarkdownLinkRef {
    pub fn set_href(&self, v: &str) {
        let Some(mut inner) = self.borrow_mut() else {
            return;
        };
        // Drawn again with the url it has: a draw sets it each time.
        if inner.href != v {
            inner.href.clear();
            inner.href.push_str(v);
        }
    }
}

#[derive(Clone, Debug, Default)]
pub enum MarkdownAction {
    #[default]
    None,
    /// A `[text](url)` link was clicked, with the key modifiers held during
    /// the click, so a desktop host can open links on Cmd/Ctrl-click only
    /// and leave plain clicks free for selecting text; touch hosts, which
    /// have no modifiers, open on every tap.
    LinkNavigated {
        url: String,
        modifiers: KeyModifiers,
    },
}

#[cfg(all(test, not(all(target_arch = "wasm32", target_feature = "atomics"))))]
#[path = "../../../../platform/src/test_alloc.rs"]
mod test_alloc;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{html::guard_test_support, widget_async::with_isolate, CxSplashVmExt};

    /// A redraw walks the parse it has; a new body, by `set_text` or by script, is parsed again.
    #[test]
    fn a_redraw_does_not_parse_the_body_again() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(crate::script_mod);
        let pass = DrawPass::new(&mut cx);
        let mut list = DrawList2d::new(&mut cx);
        let mut md = cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, {use mod.widgets.* Markdown{selectable: true body: "first"}});
            Markdown::script_from_value(vm, value)
        });
        let mut draw = |cx: &mut Cx, md: &mut Markdown| {
            guard_test_support::frame(cx, &pass, &mut list, |cx| {
                md.draw_walk_all(cx, &mut Scope::empty(), Walk::fixed(240., 100.));
            });
            md.tracked_text().to_string()
        };
        assert!(draw(&mut cx, &mut md).contains("first"));

        let row = "- a **bold** word and `code` in a list item\n- [a link](https://example.invalid/) after it\n";
        let body = format!("# Title\n\n3. three\n4. four\n\n{}\n| a | b |\n|---|--:|\n| 1 | 2 |\n", row.repeat(20));
        md.set_text(&mut cx, &body);
        assert!(md.events.is_none());
        let shown = draw(&mut cx, &mut md);
        assert!(shown.contains("bold") && !shown.contains("first"), "{shown}");
        let parsed = md.events.as_ref().unwrap().as_ptr();
        for _ in 0..3 {
            assert_eq!(draw(&mut cx, &mut md), shown);
        }
        assert_eq!(md.events.as_ref().unwrap().as_ptr(), parsed);

        cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, {use mod.widgets.* Markdown{selectable: true body: "second"}});
            md.script_apply(vm, &Apply::Reload, &mut Scope::empty(), value);
        });
        assert!(draw(&mut cx, &mut md).contains("second"));
    }

    /// A redraw allocates nothing, whatever the document's length: no event, bullet, link url, tag
    /// or image destination makes a heap block, whether the picture is drawn or its alt text is.
    /// Links and pictures keep their own widgets: one taking the other's place remakes both.
    #[cfg(not(all(target_arch = "wasm32", target_feature = "atomics")))]
    #[test]
    fn a_longer_body_redraws_without_more_allocations() {
        use crate::makepad_draw::image_cache::{ensure_image_cache, ImageCache};
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(crate::script_mod);
        ensure_image_cache(&mut cx);
        let dirs = PictureDirs::new(Path::new(if cfg!(windows) { r"C:\virtual\docs" } else { "/virtual/docs" })).unwrap();
        let texture = Texture::new_with_format(&mut cx, TextureFormat::VecBGRAu8_32 {
            width: 2, height: 2, data: Some(vec![0xffff_ffff; 4]), updated: TextureUpdated::Full,
        });
        cx.get_global::<ImageCache>().insert_loaded(dirs.base().join("local.png"), texture);
        let text = "- a **bold** word\n  - H<sub>2</sub>O and [a link](https://example.invalid/)\n\n1. one\n\n";
        let svg = "![d](data:image/svg+xml,%3Csvg%20xmlns=%22http://www.w3.org/2000/svg%22%20width=%224%22%20height=%224%22/%3E)\n\n";
        let mut steady = Vec::new();
        for (kind, image, requested) in [
            ("text", "", 0), ("http, not allowed", "![h](https://example.invalid/a.png)\n\n", 0), ("data svg", svg, 1),
            ("local file", "![f](local.png)\n\n", 1), ("unavailable", "![none](ftp://example.invalid/)\n\n", 0),
        ] {
            for rows in [4, 40] {
                let pass = DrawPass::new(&mut cx);
                let mut list = DrawList2d::new(&mut cx);
                let mut md = cx.with_vm(|vm| {
                    let value = crate::script_eval!(vm, {use mod.widgets.* Markdown{}});
                    Markdown::script_from_value(vm, value)
                });
                md.set_picture_dirs(&mut cx, Some(&dirs));
                md.set_text(&mut cx, &format!("{}| a | b |\n|---|--:|\n| 1 | 2 |\n", format!("{text}{image}").repeat(rows)));
                let mut frame = |md: &mut Markdown| {
                    let mut allocations = 0;
                    guard_test_support::frame(&mut cx, &pass, &mut list, |cx| {
                        allocations = test_alloc::measured(|| { md.draw_walk_all(cx, &mut Scope::empty(), Walk::fixed(240., 100.)); });
                    });
                    allocations
                };
                assert!(frame(&mut md) > 0, "premise: the first draw parses and shapes");
                for _ in 0..3 {
                    frame(&mut md);
                }
                steady.push((kind, rows, std::array::from_fn::<usize, 6, _>(|_| frame(&mut md))));
                assert_eq!(md.image_requests.len(), requested * rows, "{kind}");
                assert_eq!(md.image_sources.len(), if image.is_empty() { 0 } else { rows }, "{kind}");
            }
        }
        assert!(steady.iter().all(|(_, _, frames)| *frames == [0; 6]), "allocations of each redraw: {steady:?}");
    }

    /// What a destination resolved to is read back until the destination, the folders or the
    /// owner's resolver change; an owner's resolver is asked at every draw.
    #[test]
    fn a_resolved_image_follows_its_destination_folders_and_resolver() {
        let docs = |name: &str| PictureDirs::new(&Path::new(if cfg!(windows) { r"C:\" } else { "/" }).join(name)).unwrap();
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(crate::script_mod);
        let pass = DrawPass::new(&mut cx);
        let mut list = DrawList2d::new(&mut cx);
        let mut md = cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, {use mod.widgets.* Markdown{}});
            Markdown::script_from_value(vm, value)
        });
        let mut sources = |md: &mut Markdown, cx: &mut Cx| {
            guard_test_support::frame(cx, &pass, &mut list, |cx| { md.draw_walk_all(cx, &mut Scope::empty(), Walk::fixed(240., 100.)); });
            md.image_sources.iter().map(|known| known.source.clone()).collect::<Vec<_>>()
        };
        let file = |dirs: &PictureDirs, name: &str| Some(ImageSource::FileIn { path: dirs.base().join(name), root: dirs.root().to_path_buf() });
        let http = |url: &str| Some(ImageSource::Http(url.into()));
        let (a, b) = (docs("a"), docs("b"));
        md.set_picture_dirs(&mut cx, Some(&a));
        md.set_text(&mut cx, "![x](x.png) ![h](https://example.invalid/1)");
        assert_eq!(sources(&mut md, &mut cx), [file(&a, "x.png"), http("https://example.invalid/1")]);
        md.set_picture_dirs(&mut cx, Some(&b));
        assert_eq!(sources(&mut md, &mut cx), [file(&b, "x.png"), http("https://example.invalid/1")]);
        md.set_text(&mut cx, "![h](https://example.invalid/2) ![x](y.png) ![x](x.png)");
        assert_eq!(sources(&mut md, &mut cx), [http("https://example.invalid/2"), file(&b, "y.png"), file(&b, "x.png")]);
        md.set_text(&mut cx, "![x](y.png)");
        assert_eq!(sources(&mut md, &mut cx), [file(&b, "y.png")]);

        let answers = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let asked = answers.clone();
        md.set_image_resolver(&mut cx, Some(Arc::new(move |_| {
            Some(ImageSource::Data(format!("data:,{}", asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed))))
        })));
        for n in 0..2 {
            assert_eq!(sources(&mut md, &mut cx), [Some(ImageSource::Data(format!("data:,{n}")))]);
        }
        md.set_image_resolver(&mut cx, None);
        assert_eq!(sources(&mut md, &mut cx), [file(&b, "y.png")]);
    }

    #[test]
    fn markdown_link_obeys_open_url_grant() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(crate::script_mod);
        cx.global::<crate::widget_hooks::IsolateFamilies>().0.push(crate::rich_text_mod);
        let pass = DrawPass::new(&mut cx);
        let mut list = DrawList2d::new(&mut cx);
        let default = cx.alloc_splash_vm();
        let granted = cx.alloc_splash_vm_with_grants(HostGrants::OPEN_URL, None);
        for (vm, allowed) in [(default, false), (granted, true)] {
            with_isolate(&mut cx, vm, |cx| {
                let mut link = cx.with_vm(|vm| {
                    let value = crate::script_eval!(vm, {use mod.widgets.* MarkdownLink{text: "go" href: "https://example.invalid/"}});
                    MarkdownLink::script_from_value(vm, value)
                });
                guard_test_support::frame(cx, &pass, &mut list, |cx| {
                    link.draw_walk_all(cx, &mut Scope::empty(), Walk::fixed(80., 30.));
                });
                let area = link.area();
                let actions = guard_test_support::click(cx, &mut link, area);
                assert!(actions.iter().any(|a| matches!(a.as_widget_action().cast(), crate::button::ButtonAction::Clicked(_))),
                    "pointer click reached the Markdown link in both isolates");
                let urls: Vec<_> = actions.iter().filter_map(|action| match action.as_widget_action().cast() {
                    MarkdownAction::LinkNavigated { url, .. } => Some(url),
                    _ => None,
                }).collect();
                assert_eq!(urls, if allowed { vec!["https://example.invalid/"] } else { vec![] },
                    "Markdown link may emit its navigation URL only with OPEN_URL");
            });
            cx.free_splash_vm(vm);
        }
    }

    #[test]
    fn pictures_resolve_through_the_owner_policy() {
        use crate::makepad_draw::image_cache::{ensure_image_cache, ImageCache};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex;

        const UNC: &str = r"\\192.0.2.1\s\x.png";
        const MARKDOWN_UNC: &str = r"\\\\192.0.2.1\\s\\x.png";
        for src in [UNC, "//192.0.2.1/s/x.png", r"\\?\C:\x.png", r"\\.\PhysicalDrive0", r"/\h\s", r"\/h/s"] {
            assert!(is_network_path(src), "two leading separators mark {src:?} as a network path");
        }
        for src in ["/abs/a.png", "./a.png", r"C:\a.png"] {
            assert!(!is_network_path(src), "an ordinary path {src:?} is local");
        }
        for src in ["/dev/zero", "/proc/self/environ", "/sys/x", "/net/h/x.png", "/Network/Servers/h/x.png"] {
            assert_eq!(is_device_path(Path::new(src)), cfg!(unix), "special directory in {src:?} is refused on Unix");
        }
        assert_eq!(is_device_path(Path::new("/DEV/zero")), cfg!(target_os = "macos"),
            "the platform determines prefix case sensitivity");
        assert!(!is_device_path(Path::new(r"C:\dev\docs\a.png")), "a Windows folder named dev is ordinary");
        // A path every platform refuses as a device.
        let device = if cfg!(windows) { r"C:\x\nul.png" } else { "/dev/zero" };
        for src in ["/devices.png", "/folder/a/console.png"] {
            assert!(!is_device_path(Path::new(src)), "ordinary component in {src:?} is allowed");
        }
        assert_eq!(is_device_path(Path::new("/a/nul.png")), cfg!(windows), "Windows devices are checked in any component");
        // A platform root, so the base is absolute everywhere.
        let plat = |p: &str| if cfg!(windows) { PathBuf::from(format!("C:{p}")) } else { PathBuf::from(p) };
        let url = |p: &str| if cfg!(windows) { format!("file:///C:{p}") } else { format!("file://{p}") };
        let docs = PictureDirs::new(&plat("/docs")).unwrap();
        let base = Some(&docs);
        let in_docs = |p: &str| Some(ImageSource::FileIn { path: plat(p), root: docs.root().to_path_buf() });
        for src in ["smb://h/x.png", "SMB://h/x.png", "afp://h/x.png", "file://h/s/x.png", "file:////h/s/x.png",
            "ab:c.png", UNC, "../../dev/zero", "", &url("/abs/a.png"), &url("/docs/%2e%2e/x.png")] {
            assert_eq!(default_image_source(src, base), None, "default policy refuses {src:?}");
        }
        for (src, path) in [(url("/docs/a%20b.png"), "/docs/a b.png"), (url("/docs/a.png").replacen("file://", "FILE://localhost", 1), "/docs/a.png")] {
            assert_eq!(default_image_source(&src, base), in_docs(path),
                "only a local file URL decodes its percent escapes in {src:?}");
        }
        assert_eq!(default_image_source("a%20b.png", base), in_docs("/docs/a%20b.png"),
            "a relative path keeps its percent escapes");
        assert_eq!(default_image_source("data:abc", base), Some(ImageSource::Data("data:abc".into())), "data is inline");
        assert_eq!(default_image_source("HTTPS://192.0.2.1/x", base), Some(ImageSource::Http("HTTPS://192.0.2.1/x".into())),
            "HTTP scheme matching ignores case");

        let dir = std::env::temp_dir().join(format!("markdown-pictures-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let p = dir.join("p.png");
        let q = dir.join("q.png");
        let png = makepad_base64::base64_decode(b"iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAYAAABytg0kAAAAEElEQVR4nGNgaGD4D8YwBgAw9AX9i91uTAAAAABJRU5ErkJggg==").unwrap();
        for path in [&p, &q] { std::fs::write(path, &png).unwrap(); }
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(crate::script_mod);
        cx.global::<crate::widget_hooks::IsolateFamilies>().0.push(crate::rich_text_mod);
        ensure_image_cache(&mut cx);
        let pass = DrawPass::new(&mut cx);
        let mut list = DrawList2d::new(&mut cx);
        let local = cx.alloc_splash_vm_with_grants(HostGrants::LOCAL_RESOURCES, None);
        let none = cx.alloc_splash_vm();
        let widget = |cx: &mut Cx| cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, {use mod.widgets.* Markdown{selectable: true}});
            Markdown::script_from_value(vm, value)
        });
        let mut draw = |cx: &mut Cx, md: &mut Markdown, body: &str| {
            let mut host = MarkdownHost::default();
            guard_test_support::frame(cx, &pass, &mut list, |cx| {
                let events = Parser::new_ext(body, Options::ENABLE_MATH).into_offset_iter();
                md.draw_events(cx, Walk::fixed(240., 100.), body, events, &mut host);
            });
            host.pieces
        };
        let keys = |md: &Markdown| md.image_requests.values().cloned().collect::<Vec<_>>();
        let placeholder = |cx: &Cx, md: &mut Markdown, item_number| {
            let item = md.existing_item(LiveId(item_number));
            assert_eq!(item.text(), "image not available", "a refused picture has a visible label");
            let rect = item.area().rect(cx);
            assert!(rect.size.x > 0. && rect.size.y > 0., "the placeholder occupies space in the flow");
            let offset = md.object_at(cx, rect.center()).expect("a press selects the placeholder as an object");
            assert!(md.tracked_text()[offset..].starts_with('\u{fffc}'), "the placeholder is one tracked object");
        };
        with_isolate(&mut cx, local, |cx| {
            let mut md = widget(cx);
            md.set_picture_dirs(cx, PictureDirs::new(&dir).as_ref());
            let body = format!("![p](p.png) ![u]({MARKDOWN_UNC}) ![v](<//192.0.2.1/s/x.png>) ![d]({device})");
            draw(cx, &mut md, &body);
            assert_eq!(keys(&md), vec![(p.to_string_lossy().into_owned(), Some(p.clone()))], "only the local raster is requested");
            for n in 2..=4 { placeholder(cx, &mut md, n); }
            for refused in [UNC, "//192.0.2.1/s/x.png", device] {
                assert!(!cx.get_global::<ImageCache>().map.contains_key(Path::new(refused)), "no cache entry for {refused:?}");
            }

            let calls = Arc::new(AtomicUsize::new(0));
            let destinations = Arc::new(Mutex::new(Vec::new()));
            let resolver: ImageResolver = {
                let (calls, destinations, q) = (calls.clone(), destinations.clone(), q.clone());
                Arc::new(move |dest| {
                    calls.fetch_add(1, Ordering::Relaxed);
                    destinations.lock().unwrap().push(dest.to_owned());
                    (dest == "blob:ok").then(|| ImageSource::File(q.clone()))
                })
            };
            let mut owned = widget(cx);
            owned.set_picture_dirs(cx, PictureDirs::new(&dir).as_ref());
            owned.set_image_resolver(cx, Some(resolver));
            draw(cx, &mut owned, &format!("![p](p.png) ![u]({MARKDOWN_UNC}) ![b](blob:ok)"));
            assert_eq!(calls.load(Ordering::Relaxed), 3, "every destination was offered to the owner once");
            assert_eq!(*destinations.lock().unwrap(), ["p.png", UNC, "blob:ok"], "the owner receives parser destinations");
            assert_eq!(keys(&owned), vec![(q.to_string_lossy().into_owned(), Some(q.clone()))], "only the owner's file is requested");
            for n in 1..=2 { placeholder(cx, &mut owned, n); }
            for refused in [UNC, device] {
                owned.set_image_resolver(cx, Some(Arc::new(move |_| Some(ImageSource::File(refused.into())))));
                draw(cx, &mut owned, "![picture](blob:ok)");
                placeholder(cx, &mut owned, 1);
                assert!(keys(&owned).is_empty(), "an owner cannot return the special path {refused:?}");
            }
            // An owner's `File` is absolute and keeps its place; a relative one shows as unavailable.
            let outside = std::env::temp_dir().join(format!("markdown-outside-{}.png", std::process::id()));
            std::fs::write(&outside, &png).unwrap();
            let mut bare = widget(cx);
            for (md, with_base) in [(&mut owned, true), (&mut bare, false)] {
                if with_base { md.set_picture_dirs(cx, PictureDirs::new(&dir).as_ref()); }
                md.set_image_resolver(cx, Some(Arc::new(|_| Some(ImageSource::File("pics/a.png".into())))));
                draw(cx, md, "![picture](blob:ok)");
                placeholder(cx, md, 1);
                assert!(keys(md).is_empty(), "a relative File answer is unavailable (base set: {with_base})");
                let file = outside.clone();
                md.set_image_resolver(cx, Some(Arc::new(move |_| Some(ImageSource::File(file.clone())))));
                draw(cx, md, "![picture](blob:ok)");
                assert_eq!(keys(md), vec![(outside.to_string_lossy().into_owned(), Some(outside.clone()))],
                    "an absolute File outside the base is drawn (base set: {with_base})");
            }
            // A `FileIn` answer is read only inside its root.
            for (root, drawn) in [(dir.clone(), true), (dir.join("sub"), false)] {
                let answer = ImageSource::FileIn { path: q.clone(), root: root.clone() };
                owned.set_image_resolver(cx, Some(Arc::new(move |_| Some(answer.clone()))));
                draw(cx, &mut owned, "![picture](blob:ok)");
                if drawn {
                    assert_eq!(keys(&owned), vec![(q.to_string_lossy().into_owned(), Some(q.clone()))], "a FileIn inside its root is drawn");
                } else {
                    placeholder(cx, &mut owned, 1);
                    assert!(keys(&owned).is_empty(), "a FileIn outside its root is unavailable");
                }
            }
            std::fs::remove_file(&outside).unwrap();
            let body = format!("![a `code` $x$]({MARKDOWN_UNC})");
            let pieces = draw(cx, &mut md, &body);
            assert_eq!(pieces, [MarkdownPiece { src: 0..body.len(), flat: 0..'\u{fffc}'.len_utf8(), identity: false }],
                "the entire alt subtree maps to one object");
            assert_eq!(md.tracked_text(), "\u{fffc}", "the alt's text, code and math are skipped");
            assert!(md.math_checks.is_empty(), "no math item was prepared");

            let image = crate::makepad_draw::image_cache::decode_image_from_data(&png).unwrap().into_new_texture(cx);
            cx.get_global::<ImageCache>().insert_loaded(p.clone(), image);
            draw(cx, &mut md, "![p](p.png)");
            let old = md.existing_item(LiveId(1)).as_image();
            assert!(old.has_texture(), "the first picture has its raster texture");
            std::fs::write(dir.join("next.svg"), br#"<svg width="4" height="4"/>"#).unwrap();
            draw(cx, &mut md, "![s](next.svg)");
            assert!(!old.has_texture(), "the recycled widget clears the previous raster when the SVG is requested");
        });
        with_isolate(&mut cx, none, |cx| {
            let mut md = widget(cx);
            let q = q.clone();
            md.set_image_resolver(cx, Some(Arc::new(move |_| Some(ImageSource::File(q.clone())))));
            draw(cx, &mut md, "![fallback](blob:ok)");
            assert!(keys(&md).is_empty(), "a resolver cannot grant file access");
            assert_eq!(md.tracked_text(), "fallback", "a missing grant draws the alt text");
        });
        cx.free_splash_vm(local);
        cx.free_splash_vm(none);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn markdown_inline_images_obey_network_and_local_resource_grants() {
        use crate::makepad_draw::image_cache::{ensure_image_cache, ImageCache};
        use crate::makepad_platform::makepad_network::{
            EventSink, HttpMethod, HttpRequest, NetworkBackend, NetworkError, NetworkRuntime, WsSend,
        };
        use std::sync::Mutex;

        const DATA_SVG: &str = "data:image/svg+xml,%3Csvg%20xmlns=%22http://www.w3.org/2000/svg%22%20width=%224%22%20height=%224%22/%3E";
        const HTTP_PNG: &str = "https://example.invalid/a.png";
        const REL_PNG: &str = "./local.png";
        // A platform root, so the base is absolute everywhere.
        let base = PictureDirs::new(Path::new(if cfg!(windows) { r"C:\virtual\docs" } else { "/virtual/docs" })).unwrap();
        let rel_file = base.base().join("local.png");
        let rel_key = rel_file.to_string_lossy().into_owned();
        let file_png_path = base.base().join("pics").join("local.png");
        let file_png = if cfg!(windows) { format!("file:///{}", file_png_path.to_string_lossy().replace('\\', "/")) }
            else { format!("file://{}", file_png_path.to_string_lossy()) };
        let file_png = file_png.as_str();
        let file_key = file_png_path.to_string_lossy().into_owned();

        #[derive(Default)]
        struct RecordingNetworkBackend {
            started: Mutex<Vec<(HttpMethod, String)>>,
        }
        impl NetworkBackend for RecordingNetworkBackend {
            fn http_start(&self, _: LiveId, request: HttpRequest, _: EventSink) -> Result<(), NetworkError> {
                self.started.lock().unwrap().push((request.method, request.url));
                Ok(())
            }
            fn http_cancel(&self, _: LiveId) -> Result<(), NetworkError> { Ok(()) }
            fn ws_open(&self, _: LiveId, _: HttpRequest, _: EventSink) -> Result<(), NetworkError> { Ok(()) }
            fn ws_send(&self, _: LiveId, _: WsSend) -> Result<(), NetworkError> { Ok(()) }
            fn ws_close(&self, _: LiveId) -> Result<(), NetworkError> { Ok(()) }
        }

        let mut cx = Cx::new(Box::new(|_, _| {}));
        let backend = Arc::new(RecordingNetworkBackend::default());
        cx.net = Arc::new(NetworkRuntime::with_backend(backend.clone()));
        cx.with_vm(crate::script_mod);
        cx.global::<crate::widget_hooks::IsolateFamilies>().0.push(crate::rich_text_mod);
        ensure_image_cache(&mut cx);
        let tex = Texture::new_with_format(&mut cx, TextureFormat::VecBGRAu8_32 {
            width: 2, height: 2, data: Some(vec![0xffff_ffff; 4]), updated: TextureUpdated::Full,
        });
        let cache = cx.get_global::<ImageCache>();
        cache.insert_loaded(PathBuf::from(REL_PNG), tex.clone());
        cache.insert_loaded(file_png_path.clone(), tex);

        let pass = DrawPass::new(&mut cx);
        let mut list = DrawList2d::new(&mut cx);
        let none = cx.alloc_splash_vm();
        let local = cx.alloc_splash_vm_with_grants(HostGrants::LOCAL_RESOURCES, None);
        let net = cx.alloc_splash_vm_with_grants(HostGrants::NETWORK, None);
        let body = format!("![d]({DATA_SVG}) ![h]({HTTP_PNG}) ![r]({REL_PNG}) ![f]({file_png})");

        for vm in [none, local, net] {
            with_isolate(&mut cx, vm, |cx| {
                for load_http in [false, true] {
                    for (src, allowed) in [
                        (DATA_SVG, true), ("data:image/png;base64,AAAA", true),
                        ("http://example.invalid/a.png", vm == net && load_http), (HTTP_PNG, vm == net && load_http),
                        (REL_PNG, vm == local), ("./local.svg", vm == local), (file_png, vm == local),
                    ] {
                        assert_eq!(image_allowed(cx, &default_image_source(src, Some(&base)).unwrap(), load_http), allowed,
                            "scheme gate for {src} under {:?}, load_http={load_http}", cx.script_data.std.grants());
                    }
                }
            });
        }
        for (vm, load_http) in [(none, true), (local, true), (net, false), (net, true)] {
            with_isolate(&mut cx, vm, |cx| {
                let mut md = cx.with_vm(|vm| {
                    let v = crate::script_eval!(vm, {use mod.widgets.* Markdown{}});
                    Markdown::script_from_value(vm, v)
                });
                md.load_http_images = load_http;
                md.set_picture_dirs(cx, Some(&base));
                md.set_text(cx, &body);
                guard_test_support::frame(cx, &pass, &mut list, |cx| {
                    md.draw_walk_all(cx, &mut Scope::empty(), Walk::fixed(240., 100.));
                });
                let mut expected = vec![(DATA_SVG, None)];
                if vm == local {
                    expected.extend([(rel_key.as_str(), Some(rel_file.clone())), (file_key.as_str(), Some(file_png_path.clone()))]);
                }
                let http = vm == net && load_http;
                if http { expected.push((HTTP_PNG, Some(PathBuf::from(HTTP_PNG)))); }
                let mut requests: Vec<_> = md.image_requests.values().map(|(src, key)| (src.as_str(), key.clone())).collect();
                expected.sort();
                requests.sort();
                assert_eq!(requests, expected, "draw requested only authorized images under {:?}, load_http={load_http}", cx.script_data.std.grants());
                let started = std::mem::take(&mut *backend.started.lock().unwrap());
                assert_eq!(started, if http { vec![(HttpMethod::GET, HTTP_PNG.to_owned())] } else { vec![] },
                    "only a NETWORK-enabled HTTP draw starts a GET");
            });
        }
        assert_eq!(default_image_source(file_png, Some(&base)),
            Some(ImageSource::FileIn { path: file_png_path.clone(), root: base.root().to_path_buf() }),
            "the default policy's local result carries the dirs' root");
        for vm in [none, local, net] { cx.free_splash_vm(vm); }
    }

    #[test]
    fn relative_images_read_from_the_base_folder() {
        // A platform root, so the paths below are absolute everywhere.
        let plat = |p: &str| if cfg!(windows) { PathBuf::from(format!("C:{p}")) } else { PathBuf::from(p) };
        let base = plat("/docs/notes");
        let dirs = PictureDirs::new(&base).unwrap();
        let joined = |src: &str| default_image_source(src, Some(&dirs));
        let local = |p: PathBuf| Some(ImageSource::FileIn { path: p, root: base.clone() });
        assert_eq!(joined("pics/a.png"), local(base.join("pics/a.png")), "a relative path joins the base");
        assert_eq!(joined("file://pics/a.png"), None, "file URLs with remote hosts are refused");
        assert_eq!(joined("pics/../a.png"), local(base.join("a.png")), "parent components resolve after joining");
        for src in ["../a.png", "pics/../../a.png", "../../../../dev/null", "../notes-other/a.png"] {
            assert_eq!(joined(src), None, "{src:?} climbs above the base");
        }
        let url = |p: &Path| if cfg!(windows) { format!("file:///C:{}", p.to_string_lossy().trim_start_matches("C:")) }
            else { format!("file://{}", p.to_string_lossy()) };
        let inside = base.join("pics/a.png");
        assert_eq!(joined(&inside.to_string_lossy()), local(inside.clone()), "an absolute path inside the base is kept");
        assert_eq!(joined(&url(&inside)), local(inside), "a file URL inside the base is kept");
        let outside = std::env::temp_dir().join("a.png");
        for src in [outside.to_string_lossy().into_owned(), url(&outside), plat("/docs/notes/../x.png").to_string_lossy().into_owned(),
            plat("/docs/notes-other/a.png").to_string_lossy().into_owned(), base.to_string_lossy().into_owned()] {
            assert_eq!(joined(&src), None, "{src:?} is outside the base");
        }
        assert_eq!(default_image_source(&plat("/docs/notes/a.png").to_string_lossy(), None), None, "with no base an absolute path names no file");
        assert_eq!(default_image_source("pics/a.png", PictureDirs::new(Path::new("notes")).as_ref()), None, "a relative base names no file");
        let http = "https://example.invalid/a.png";
        let data = "data:image/png;base64,AAAA";
        assert_eq!(joined(http), Some(ImageSource::Http(http.into())), "HTTP keeps its URL");
        assert_eq!(joined(data), Some(ImageSource::Data(data.into())), "data keeps its URL");
        assert_eq!(joined(""), None, "an empty destination is refused");
        for src in ["pics/a.png", "./a.png", "../../../../dev/null"] {
            assert_eq!(default_image_source(src, None), None, "with no base the relative {src:?} names no file");
        }
        if cfg!(unix) {
            assert_eq!(default_image_source("\\", PictureDirs::new(Path::new("/")).as_ref()), None, "a `\\` under the root joins to the network prefix `/\\`");
        }
        assert_eq!(PictureDirs::new(Path::new("notes")), None, "a relative base names no folders");

        let (guide, ws) = (plat("/ws/docs/guide"), plat("/ws"));
        let wide = PictureDirs::in_root(&guide, &ws).unwrap();
        assert_eq!((wide.base(), wide.root()), (guide.as_path(), ws.as_path()), "the stated root is kept");
        let in_ws = |src: &str| default_image_source(src, Some(&wide));
        let file = |p: &str| Some(ImageSource::FileIn { path: plat(p), root: ws.clone() });
        assert_eq!(in_ws("../images/a.png"), file("/ws/docs/images/a.png"), "a sibling folder is inside the root");
        assert_eq!(in_ws("../../a.png"), file("/ws/a.png"), "the root's own folder is inside it");
        assert_eq!(in_ws("pics/a.png"), file("/ws/docs/guide/pics/a.png"), "the base still joins");
        for src in ["../../../a.png", "../..", "../../../ws-other/a.png", "../../../../dev/null"] {
            assert_eq!(in_ws(src), None, "{src:?} leaves the root");
        }
        let narrow = PictureDirs::new(&plat("/ws/docs")).unwrap();
        for root in [plat("/other"), plat("/"), PathBuf::from("ws")] {
            assert_eq!(PictureDirs::in_root(&plat("/ws/docs"), &root), Some(narrow.clone()), "root {root:?} is not used");
        }
        assert_eq!(default_image_source("../a.png", PictureDirs::in_root(&plat("/ws/docs"), &plat("/other")).as_ref()), None,
            "an unrelated root leaves the base the limit");

        let echo: ImageResolver = Arc::new(|src: &str| Some(ImageSource::File(src.into())));
        assert_eq!(image_source("../../../../dev/null", None, Some(&echo)), None, "an owner's relative file names no file");
        let blobs = PictureDirs::new(&plat("/blobs")).unwrap();
        assert_eq!(image_file_in(&blobs, Path::new("ab/cd")), Some(plat("/blobs/ab/cd")), "an owner can confine names to its folder");
        for name in ["../x", "/etc/x"] {
            assert_eq!(image_file_in(&blobs, Path::new(name)), None, "{name:?} leaves the folder");
        }
        assert_eq!(PictureDirs::new(Path::new("blobs")), None, "a relative folder confines nothing");
    }

    #[test]
    fn space_after_a_formula_that_starts_a_line_is_kept() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(crate::script_mod);
        cx.global::<crate::widget_hooks::IsolateFamilies>().0.push(crate::rich_text_mod);
        let pass = DrawPass::new(&mut cx);
        let mut list = DrawList2d::new(&mut cx);
        let vm = cx.alloc_splash_vm();
        with_isolate(&mut cx, vm, |cx| {
            let mut md = cx.with_vm(|vm| {
                let value = crate::script_eval!(vm, {use mod.widgets.* Markdown{
                    selectable: true use_math_widget: true
                    inline_math := MathView{} display_math := MathView{}
                }});
                Markdown::script_from_value(vm, value)
            });
            for (body, text) in [("$x$ is real", "\u{fffc} is real"), ("so $x$ is real", "so \u{fffc} is real")] {
                let mut host = MarkdownHost::default();
                guard_test_support::frame(cx, &pass, &mut list, |cx| {
                    let events = Parser::new_ext(body, Options::ENABLE_MATH).into_offset_iter();
                    md.draw_events(cx, Walk::fixed(240., 100.), body, events, &mut host);
                });
                assert_eq!(md.tracked_text().trim_end(), text, "{body:?}");
            }
        });
        cx.free_splash_vm(vm);
    }

    /// Bytes an owner holds load as they are: allowed under any grants, requested once under
    /// their key, shared and never encoded.
    #[test]
    fn image_source_bytes_loads_held_bytes_by_key() {
        use crate::makepad_draw::image_cache::{ensure_image_cache, ImageCache};
        let png: Arc<[u8]> = makepad_base64::base64_decode(b"iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAYAAABytg0kAAAAEElEQVR4nGNgaGD4D8YwBgAw9AX9i91uTAAAAABJRU5ErkJggg==").unwrap().into();
        let key = "ab".repeat(32);
        let source = ImageSource::Bytes { key: key.clone(), bytes: png.clone() };
        assert_eq!(picture_bytes(&source).as_deref(), Some(&*png), "a print reads the held bytes");
        assert_eq!(source.file_path(), None, "held bytes name no file");

        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(crate::script_mod);
        cx.global::<crate::widget_hooks::IsolateFamilies>().0.push(crate::rich_text_mod);
        ensure_image_cache(&mut cx);
        let pass = DrawPass::new(&mut cx);
        let mut list = DrawList2d::new(&mut cx);
        let none = cx.alloc_splash_vm();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let resolver: ImageResolver = {
            let (calls, source) = (calls.clone(), source.clone());
            Arc::new(move |dest| {
                calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                (dest == "blob:held").then(|| source.clone())
            })
        };
        let answer = image_source("blob:held", None, Some(&resolver));
        assert!(matches!(&answer, Some(ImageSource::Bytes { bytes, .. }) if Arc::ptr_eq(bytes, &png)), "the owner's answer keeps its bytes shared");
        with_isolate(&mut cx, none, |cx| {
            assert!(image_allowed(cx, &source, false), "held bytes need no grant");
            let mut md = cx.with_vm(|vm| {
                let v = crate::script_eval!(vm, {use mod.widgets.* Markdown{}});
                Markdown::script_from_value(vm, v)
            });
            md.set_image_resolver(cx, Some(resolver));
            md.set_text(cx, "![shot](blob:held) ![gone](blob:other)");
            let cache_key = PathBuf::from(format!("bytes:{key}"));
            for frame in 0..2 {
                guard_test_support::frame(cx, &pass, &mut list, |cx| {
                    md.draw_walk_all(cx, &mut Scope::empty(), Walk::fixed(240., 100.));
                });
                let requests: Vec<_> = md.image_requests.values().cloned().collect();
                assert_eq!(requests, vec![(key.clone(), Some(cache_key.clone()))], "frame {frame}: one request, named by the key");
            }
            assert!(cx.get_global::<ImageCache>().map.keys().all(|path| !path.to_string_lossy().starts_with("data:")), "nothing was encoded as a data URL");
        });
        cx.free_splash_vm(none);
    }
}
