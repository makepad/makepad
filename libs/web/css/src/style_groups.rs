#![forbid(unsafe_code)]
//! The reset groups of [`BoxStyle`]: non-inherited properties that layout reads
//! rarely or that change together, kept behind shared [`Arc`]s.
//!
//! A default `BoxStyle` points every group at one process-wide initial value
//! (`INITIAL_*`), so building one allocates nothing. Writing a property goes
//! through its group's `*_mut` accessor, which copies that one group when it is
//! shared and leaves the other five pointing where they did. Two styles whose
//! group pointers match have equal groups, which [`crate::RestyleDamage`] and
//! `PartialEq` check in O(1).

pub use crate::counters::CounterList;
use crate::layout_props::{AspectRatio, GridArea, GridAutoFlow, GridLine, JustifyItems, JustifySelf, ObjectFit, ObjectPosition, TableLayout, TrackEntry, TrackSize};
use crate::layer_list::{ClipLayers, LayerList, OriginLayers, PositionLayers, RepeatLayers, SizeLayers};
use crate::style::*;
use crate::transform::{TransformOp, TransformOrigin};
use crate::values::{LengthOrAuto, LengthPercentage};
use makepad_web_types::{BlendMode, BorderStyle, Color, DecorationStyle, EdgeSizes};
use std::cell::RefCell;
use std::sync::{Arc, OnceLock};

/// Sizing constraints and the flex and gap sizing inputs.
#[derive(Clone, Debug, PartialEq)]
pub struct SizeLimits {
    pub box_sizing: BoxSizing,
    pub min_width: LengthOrAuto,
    pub min_height: LengthOrAuto,
    /// `Auto` is `none`.
    pub max_width: LengthOrAuto,
    /// `Auto` is `none`.
    pub max_height: LengthOrAuto,
    pub aspect_ratio: AspectRatio,
    pub flex_grow: f32,
    pub flex_shrink: f32,
    pub flex_basis: LengthOrAuto,
    pub row_gap: LengthPercentage,
    pub column_gap: LengthPercentage,
    /// Whether the zero length represents the normal gap.
    pub row_gap_normal: bool,
    pub column_gap_normal: bool,
}

impl Default for SizeLimits {
    fn default() -> Self {
        Self {
            box_sizing: BoxSizing::ContentBox,
            min_width: LengthOrAuto::Auto,
            min_height: LengthOrAuto::Auto,
            max_width: LengthOrAuto::Auto,
            max_height: LengthOrAuto::Auto,
            aspect_ratio: AspectRatio::AUTO,
            flex_grow: 0.0,
            flex_shrink: 1.0,
            flex_basis: LengthOrAuto::Auto,
            row_gap: LengthPercentage::ZERO,
            column_gap: LengthPercentage::ZERO,
            row_gap_normal: true,
            column_gap_normal: true,
        }
    }
}

/// Offsets and ordering of a positioned or reordered box.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PosGroup {
    /// `top`, `right`, `bottom`, `left`.
    pub inset: Edges<LengthOrAuto>,
    /// `None` is `auto`.
    pub z_index: Option<i32>,
    pub order: i32,
    /// True when an out-of-flow or floated box had an inline-level specified `display`
    /// before blockification (CSS 2.1 §10.3.7 / §10.6.4 static position).
    pub orig_display_inline: bool,
}

/// Backgrounds, borders' paint, outlines, shadows and text decorations.
#[derive(Clone, Debug, PartialEq)]
pub struct PaintGroup {
    pub background_color: Color,
    /// One entry per layer, top layer first; empty is a single `none`.
    pub background_images: Vec<BackgroundImage>,
    /// Used pictures by layer, populated on layout's copy of the computed style.
    pub background_pictures: Vec<Option<BgPicture>>,
    /// The per-layer lists below repeat cyclically over the layers.
    pub background_sizes: LayerList<SizeLayers>,
    pub background_positions: LayerList<PositionLayers>,
    pub background_repeats: LayerList<RepeatLayers>,
    pub background_origins: LayerList<OriginLayers>,
    pub background_clips: LayerList<ClipLayers>,
    /// Absolute lengths inherited even from undrawn borders.
    pub border_width_computed: EdgeSizes,
    /// Top, right, bottom, left.
    pub border_style: [BorderStyle; 4],
    /// Top, right, bottom, left; `currentcolor` is resolved.
    pub border_color: [Color; 4],
    /// Bit per side whose computed color is the currentcolor keyword.
    pub border_color_current: u8,
    /// Top-left, top-right, bottom-right, bottom-left.
    pub border_radius: [LengthPercentage; 4],
    /// Used width: zero when `outline-style` is `none`.
    pub outline_width: f32,
    /// Absolute length inherited even when the outline is undrawn.
    pub outline_width_computed: f32,
    pub outline_style: BorderStyle,
    /// `outline-style: auto`, the UA's own focus look: a solid ring in `outline_style`, except
    /// on a form control drawn with its native face, which shows focus in that face.
    pub outline_auto: bool,
    /// `currentcolor` is resolved.
    pub outline_color: Color,
    /// Whether the computed outline color is the `currentcolor` keyword.
    pub outline_color_current: bool,
    /// May be negative.
    pub outline_offset: f32,
    pub box_shadow: Vec<BoxShadow>,
    pub text_decoration_line: TextDecorationLine,
    /// `None` is `currentcolor`.
    pub text_decoration_color: Option<Color>,
    pub text_decoration_style: DecorationStyle,
    /// `None` is `auto`; a percentage is of the font size.
    pub text_decoration_thickness: Option<LengthPercentage>,
    /// `None` is `auto`.
    pub text_underline_offset: Option<f32>,
    /// An author background, border, radius or border image suppresses
    /// the native face of text controls (CSS UI 4 §7.2).
    pub author_face: bool,
    /// The control uses CSS boxes instead of the platform's native face.
    pub appearance_none: bool,
}

impl Default for PaintGroup {
    fn default() -> Self {
        Self {
            background_color: Color::TRANSPARENT,
            background_images: Vec::new(),
            background_pictures: Vec::new(),
            background_sizes: LayerList::default(),
            background_positions: LayerList::default(),
            background_repeats: LayerList::default(),
            background_origins: LayerList::default(),
            background_clips: LayerList::default(),
            border_width_computed: EdgeSizes::all(3.0),
            border_style: [BorderStyle::None; 4],
            border_color: [Color::BLACK; 4],
            border_color_current: 0b1111,
            border_radius: Default::default(),
            outline_width: 0.0,
            outline_width_computed: 3.0,
            outline_style: BorderStyle::None,
            outline_auto: false,
            outline_color: Color::BLACK,
            outline_color_current: true,
            outline_offset: 0.0,
            box_shadow: Vec::new(),
            text_decoration_line: TextDecorationLine::default(),
            text_decoration_color: None,
            text_decoration_style: DecorationStyle::Solid,
            text_decoration_thickness: None,
            text_underline_offset: None,
            author_face: false,
            appearance_none: false,
        }
    }
}

/// Compositing: opacity, transforms, filters, clipping, masking and containment.
#[derive(Clone, Debug, PartialEq)]
pub struct EffectsGroup {
    pub opacity: f32,
    /// An animation supplies opacity, including identity samples.
    pub animated_opacity: bool,
    pub transform: Vec<TransformOp>,
    pub transform_origin: TransformOrigin,
    /// `translate`: x, y and z; `None` is `none`.
    pub translate: Option<(LengthPercentage, LengthPercentage, f32)>,
    /// `rotate`: the axis and the angle in radians.
    pub rotate: Option<([f32; 3], f32)>,
    pub scale: Option<[f32; 3]>,
    /// `backface-visibility: hidden`.
    pub backface_hidden: bool,
    /// Empty is `none`.
    pub filter: Vec<Filter>,
    pub backdrop_filter: Vec<Filter>,
    pub mix_blend_mode: BlendMode,
    pub isolation: Isolation,
    pub clip_path: ClipPath,
    /// CSS 2 `clip: rect(top, right, bottom, left)`: offsets from the top left of the border
    /// box, `None` for `auto`. It clips an absolutely positioned box only.
    pub clip: Option<[Option<f32>; 4]>,
    /// The mask properties; `None` when all are initial. [`BoxStyle::mask`] reads it.
    pub mask: Option<Arc<MaskStyle>>,
    /// The serialized `will-change` features; empty for `auto`.
    pub will_change: Vec<String>,
    pub container_type: ContainerType,
    pub container_font: crate::font_units::ContainerFontMetrics,
    /// `container-type: scroll-state`.
    pub scroll_state_container: bool,
    pub anchored_container: bool,
    /// The state the runtime last read from layout for a scroll-state container.
    pub scroll_state: crate::ScrollState,
    pub container_names: Vec<String>,
}

impl Default for EffectsGroup {
    fn default() -> Self {
        Self {
            opacity: 1.0,
            animated_opacity: false,
            transform: Vec::new(),
            transform_origin: TransformOrigin::default(),
            translate: None,
            rotate: None,
            scale: None,
            backface_hidden: false,
            filter: Vec::new(),
            backdrop_filter: Vec::new(),
            mix_blend_mode: BlendMode::Normal,
            isolation: Isolation::Auto,
            clip_path: ClipPath::None,
            clip: None,
            mask: None,
            will_change: Vec::new(),
            container_type: ContainerType::Normal,
            container_font: Default::default(),
            scroll_state_container: false,
            anchored_container: false,
            scroll_state: Default::default(),
            container_names: Vec::new(),
        }
    }
}

/// Grid container and grid item properties.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GridGroup {
    pub grid_template_columns: Vec<TrackEntry>,
    pub grid_template_rows: Vec<TrackEntry>,
    pub grid_auto_columns: Vec<TrackSize>,
    pub grid_auto_rows: Vec<TrackSize>,
    pub grid_auto_flow: GridAutoFlow,
    pub grid_column_start: GridLine,
    pub grid_column_end: GridLine,
    pub grid_row_start: GridLine,
    pub grid_row_end: GridLine,
    pub grid_template_areas: Vec<GridArea>,
    pub justify_items: JustifyItems,
    pub justify_self: JustifySelf,
}

/// Tables, generated content, counters, clamping and replaced-content fitting.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MiscGroup {
    pub table_layout: TableLayout,
    pub vertical_align: VerticalAlign,
    pub content: Content,
    /// `(counter name, value)` pairs, in declaration order.
    pub counter_reset: CounterList,
    pub counter_increment: CounterList,
    pub counter_set: CounterList,
    /// `-webkit-line-clamp`; `None` is `none`. [`BoxStyle::clamp_lines`] says whether it applies.
    pub line_clamp: Option<u32>,
    /// `line-clamp`, the standard property.
    pub std_line_clamp: Option<LineClamp>,
    /// `line-clamp` has `auto`: the clamp also ends at the last line that fits the box's height.
    pub std_line_clamp_auto: bool,
    /// `-webkit-box-orient: vertical`.
    pub box_orient_vertical: bool,
    /// `display` was given as `-webkit-box` or `-webkit-inline-box`.
    pub legacy_box: bool,
    pub object_fit: ObjectFit,
    pub object_position: ObjectPosition,
    pub text_overflow: TextOverflow,
}

macro_rules! reset_groups {
    ($($field:ident, $field_mut:ident, $with:ident, $ty:ident, $initial:ident;)*) => {
        $(
            static $initial: OnceLock<Arc<$ty>> = OnceLock::new();

            impl $ty {
                /// The shared initial value: allocated once per process.
                pub fn initial() -> Arc<$ty> {
                    Arc::clone(Self::initial_ref())
                }

                fn initial_ref() -> &'static Arc<$ty> {
                    $initial.get_or_init(|| Arc::new($ty::default()))
                }

                /// True when `group` is the shared initial value itself.
                pub fn is_initial(group: &Arc<$ty>) -> bool {
                    Arc::ptr_eq(group, Self::initial_ref())
                }
            }
        )*

        impl BoxStyle {
            $(
                #[inline]
                pub fn $field(&self) -> &$ty {
                    &self.$field
                }

                /// The group for writing: copied first when another style shares it.
                #[inline]
                pub fn $field_mut(&mut self) -> &mut $ty {
                    Arc::make_mut(&mut self.$field)
                }

                /// The style with `set` applied to the group: for building styles.
                pub fn $with(mut self, set: impl FnOnce(&mut $ty)) -> Self {
                    set(self.$field_mut());
                    self
                }
            )*
        }
    };
}

reset_groups! {
    limits, limits_mut, with_limits, SizeLimits, INITIAL_LIMITS;
    pos, pos_mut, with_pos, PosGroup, INITIAL_POS;
    paint, paint_mut, with_paint, PaintGroup, INITIAL_PAINT;
    fx, fx_mut, with_fx, EffectsGroup, INITIAL_FX;
    grid, grid_mut, with_grid, GridGroup, INITIAL_GRID;
    misc, misc_mut, with_misc, MiscGroup, INITIAL_MISC;
}

/// How many text colours each thread keeps an initial paint group for.
const PAINT_BY_COLOR_SLOTS: usize = 8;

impl PaintGroup {
    /// The initial group with `currentcolor` borders and outline resolved against
    /// `color`. Recently used colours are kept per thread, so the elements of one
    /// text colour share a group; another colour is built and replaces the oldest.
    pub fn initial_for_color(color: Color) -> Arc<PaintGroup> {
        let initial = Self::initial_ref();
        if initial.border_color == [color; 4] && initial.outline_color == color {
            return Arc::clone(initial);
        }
        thread_local! {
            static BY_COLOR: RefCell<Vec<(Color, Arc<PaintGroup>)>> = RefCell::new(Vec::new());
        }
        BY_COLOR.with(|cache| {
            let mut cache = cache.borrow_mut();
            if let Some(i) = cache.iter().position(|(c, _)| *c == color) {
                let hit = cache.remove(i);
                let group = Arc::clone(&hit.1);
                cache.insert(0, hit);
                return group;
            }
            let group = Arc::new(PaintGroup { border_color: [color; 4], outline_color: color, ..(**initial).clone() });
            cache.insert(0, (color, Arc::clone(&group)));
            cache.truncate(PAINT_BY_COLOR_SLOTS);
            group
        })
    }
}

impl BoxStyle {
    /// Sets `misc.legacy_box`, copying the group only when the value changes.
    pub fn set_legacy_box(&mut self, legacy: bool) {
        if self.misc.legacy_box != legacy {
            self.misc_mut().legacy_box = legacy;
        }
    }
}

/// Equal groups: the same allocation, else equal values. A group is equal to
/// itself, as `Arc<T: Eq>` is; between two allocations floats compare as
/// derived `PartialEq` does (`-0.0 == 0.0`, NaN unequal).
#[inline]
pub(crate) fn group_eq<T: PartialEq>(a: &Arc<T>, b: &Arc<T>) -> bool {
    Arc::ptr_eq(a, b) || **a == **b
}

/// [`group_eq`] for an optional shared value.
#[inline]
pub(crate) fn opt_arc_eq<T: PartialEq>(a: &Option<Arc<T>>, b: &Option<Arc<T>>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => group_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

impl PartialEq for BoxStyle {
    fn eq(&self, other: &Self) -> bool {
        // Destructured so a new field cannot be left out of the comparison.
        let BoxStyle {
            reads_viewport, inherits_color, inherits_font_size, display, position, float, clear, overflow_x, overflow_y,
            flex_direction, flex_wrap, justify_content, justify_content_stretch, align_items, align_self,
            align_content, blockify_children, width, height, margin, padding, border_width, first_letter,
            limits, pos, paint, fx, grid, misc, anim, ext,
        } = self;
        *reads_viewport == other.reads_viewport
            && *inherits_color == other.inherits_color
            && *inherits_font_size == other.inherits_font_size
            && *display == other.display
            && *position == other.position
            && *float == other.float
            && *clear == other.clear
            && *overflow_x == other.overflow_x
            && *overflow_y == other.overflow_y
            && *flex_direction == other.flex_direction
            && *flex_wrap == other.flex_wrap
            && *justify_content == other.justify_content
            && *justify_content_stretch == other.justify_content_stretch
            && *align_items == other.align_items
            && *align_self == other.align_self
            && *align_content == other.align_content
            && *blockify_children == other.blockify_children
            && *width == other.width
            && *height == other.height
            && *margin == other.margin
            && *padding == other.padding
            && *border_width == other.border_width
            && group_eq(limits, &other.limits)
            && group_eq(pos, &other.pos)
            && group_eq(paint, &other.paint)
            && group_eq(fx, &other.fx)
            && group_eq(grid, &other.grid)
            && group_eq(misc, &other.misc)
            && opt_arc_eq(first_letter, &other.first_letter)
            && opt_arc_eq(anim, &other.anim)
            && *ext == other.ext
    }
}

impl PartialEq for ComputedStyle {
    fn eq(&self, other: &Self) -> bool {
        group_eq(&self.inherited, &other.inherited)
            && self.box_style == other.box_style
            && group_eq(&self.custom_properties, &other.custom_properties)
    }
}

const _: () = assert!(std::mem::size_of::<BoxStyle>() <= 320);

impl BoxStyle {
    /// The background layers, top layer first; empty is a single `none`.
    #[inline]
    pub fn background_images(&self) -> &[BackgroundImage] {
        &self.paint.background_images
    }

    #[inline]
    pub fn opacity(&self) -> f32 {
        self.fx.opacity
    }

    #[inline]
    pub fn z_index(&self) -> Option<i32> {
        self.pos.z_index
    }

    #[inline]
    pub fn vertical_align(&self) -> VerticalAlign {
        self.misc.vertical_align
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const _: () = assert!(std::mem::size_of::<BoxStyle>() <= 320);

    fn shares_all(a: &BoxStyle, b: &BoxStyle) -> [bool; 6] {
        [
            Arc::ptr_eq(&a.limits, &b.limits),
            Arc::ptr_eq(&a.pos, &b.pos),
            Arc::ptr_eq(&a.paint, &b.paint),
            Arc::ptr_eq(&a.fx, &b.fx),
            Arc::ptr_eq(&a.grid, &b.grid),
            Arc::ptr_eq(&a.misc, &b.misc),
        ]
    }

    #[test]
    fn box_style_size_is_at_most_320_bytes_and_default_shares_initial_groups() {
        assert!(std::mem::size_of::<BoxStyle>() <= 320, "{} bytes", std::mem::size_of::<BoxStyle>());
        let (a, b) = (BoxStyle::default(), BoxStyle::default());
        assert_eq!(shares_all(&a, &b), [true; 6], "two defaults share every initial group");
        assert!(Arc::ptr_eq(&a.paint, &PaintGroup::initial()), "a default points at the process-wide initial value");
        assert!(a.anim.is_none() && a.ext.is_none() && a.first_letter.is_none(), "a default allocates nothing");
        assert_eq!(a, b);
        // Each mutator copies its own group only.
        type Mutate = fn(&mut BoxStyle);
        let mutators: [Mutate; 6] = [
            |s| s.limits_mut().flex_grow = 2.0,
            |s| s.pos_mut().z_index = Some(3),
            |s| s.paint_mut().background_color = Color::rgb(0, 128, 0),
            |s| s.fx_mut().opacity = 0.5,
            |s| s.grid_mut().justify_self = JustifySelf::Center,
            |s| s.misc_mut().line_clamp = Some(2),
        ];
        for (i, mutate) in mutators.iter().enumerate() {
            let mut c = a.clone();
            mutate(&mut c);
            let shared = shares_all(&a, &c);
            for (g, same) in shared.iter().enumerate() {
                assert_eq!(*same, g != i, "mutator {i}: group {g} shared {same}");
            }
            assert_ne!(a, c, "mutator {i} changes the style");
            let before = Arc::as_ptr(&c.paint);
            c.paint_mut().outline_offset = 1.0;
            assert!(i == 2 || before != Arc::as_ptr(&c.paint), "a shared group is copied on write");
            let unique = Arc::as_ptr(&c.paint);
            c.paint_mut().outline_offset = 2.0;
            assert_eq!(unique, Arc::as_ptr(&c.paint), "an unshared group is written in place");
        }
        // Equality between two allocations compares values, as derived `PartialEq` does.
        let mut x = BoxStyle::default();
        x.fx_mut().opacity = 0.0;
        let mut y = BoxStyle::default();
        y.fx_mut().opacity = -0.0;
        assert_eq!(x, y, "-0.0 equals 0.0");
        x.fx_mut().opacity = f32::NAN;
        y.fx_mut().opacity = f32::NAN;
        assert_ne!(x, y, "NaN in two allocations is unequal");
    }
}
