//! The theme token registry: what every design token is called, what kind of
//! value it holds, which of the three themes carry it, the range a control
//! may drive it over, and the rule that generates the accent palette.
//!
//! Why this exists. The three theme files (`theme_desktop_dark.rs`,
//! `theme_desktop_light.rs`, `theme_desktop_skeleton.rs`) are script objects
//! that only the runtime reads. The Shift+F10 tweaker's theme tab and the catalogue
//! app need a typed list to build their controls from, with a doc line and a
//! range per token, and they need to know which theme lacks what (the
//! skeleton has no contrast, tint or font-contrast knob). `THEME_TOKENS` is
//! that list. Two drift tests at the bottom keep it and the three files in
//! step in both directions: every registered token is defined exactly once in
//! every theme it claims, and every key one of the new prefixes introduces is
//! registered. A third test regenerates the accent palette and compares it to
//! the literals in the files, so the palette is provably the repo's own.
//!
//! The colour rule. Accent roles are not transcribed from any published
//! palette; they are computed here in HSL from the hue of the house seed,
//! `color_makepad` #FF5C39 (hue 10.6 degrees). Seven families share one shape
//! (a base, the colour drawn on it, a container tint and the colour drawn on
//! that): primary keeps the seed hue at saturation 0.62; secondary rotates it
//! by +30 degrees and keeps 55 percent of the saturation; tertiary rotates it
//! by -150 degrees at 80 percent; the four intents use fixed hues (error 0,
//! warning 42, success 140, info 212) and their own saturations. Per scheme
//! the lightness targets are fixed: light puts the base at 0.40 under white
//! text with a 0.90 container and 0.12 text on it; dark lifts the base to 0.74
//! over 0.18 text with a 0.30 container (saturation times 0.7) and 0.90 text on
//! it; the skeleton desaturates the three brand families entirely (0.35 base,
//! 0.80 container) and runs the intents through the light rule at saturation
//! 0.45, so a warning still reads as a warning on a grey page.
//! `color_inverse_primary` is the other scheme's primary base. The existing
//! `color_error` and `color_warning` keep their historic values in dark and
//! light and are not generated into the files; the generator still produces
//! those two bases so an override path can use them.
//!
//! Those numbers are the house's and not the rule's. `RoleTuning` carries the
//! brand saturation and both schemes' lightness targets, `Harmony` carries
//! the two rotations, and `SeedColors::neutral` says how far the grounds lean
//! toward a colour (`ground_tint`). `roles_from_seed` is the rule at the house
//! values of all of them, which is what the theme files hold; a theme built
//! from somebody's favourite colour goes through `roles_from_seed_tuned`.
//!
//! The generator is a trait (`RoleGenerator`) so a colour-science generator
//! can replace `BuiltinRoles` later without any caller changing.
//!
//! Overriding a theme has exactly two sanctioned shapes, both emitted here:
//! `theme_module_script` derives a new theme object from an existing one and
//! points `mod.theme` at it; `theme_source_with_globals` and
//! `export_theme_source` produce whole theme files. Never assign into
//! `mod.theme.x` directly: `mod.theme` is the shared base object, and such a
//! write mutates it for every widget that was built from it. A style sheet is
//! the one thing that does, and `export_sheet_source`, which writes one, says
//! what makes it the exception.

use crate::desktop_style::SheetEntry;
use crate::makepad_platform::{LiveId, ScriptMod, ScriptObject, ScriptVm, ScriptVmBase, ScriptVmCx, ScriptVmHost};
use crate::script_eval;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// One of the three themes shipped with the library.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Scheme {
    Dark,
    Light,
    Skeleton,
}

impl Scheme {
    pub const ALL: [Scheme; 3] = [Scheme::Dark, Scheme::Light, Scheme::Skeleton];

    /// The key under `mod.themes`.
    pub fn theme_name(self) -> &'static str {
        match self {
            Scheme::Dark => "dark",
            Scheme::Light => "light",
            Scheme::Skeleton => "skeleton",
        }
    }

    /// The theme file's source text, as compiled into this library.
    pub fn source(self) -> &'static str {
        match self {
            Scheme::Dark => include_str!("theme_desktop_dark.rs"),
            Scheme::Light => include_str!("theme_desktop_light.rs"),
            Scheme::Skeleton => include_str!("theme_desktop_skeleton.rs"),
        }
    }
}

/// The tab a token belongs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TokenGroup {
    /// The knobs everything else derives from.
    Global,
    Space,
    Size,
    Radius,
    Elevation,
    /// The moulded-surface material: its light, relief and finish.
    Material,
    Motion,
    State,
    Type,
    ColorAccent,
    ColorSurface,
    ColorStatus,
}

/// The kind of value a token holds; decides which control edits it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TokenKind {
    Color,
    /// Layout points.
    Length,
    Seconds,
    /// 0..1.
    Opacity,
    /// A unitless multiplier or exponent.
    Factor,
    FontSize,
    /// An `Ease` value from the animator module.
    Ease,
    /// A `TextStyle` object.
    TextStyle,
}

/// One registered token.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TokenSpec {
    pub name: &'static str,
    pub group: TokenGroup,
    pub kind: TokenKind,
    /// One plain sentence for the control's tooltip.
    pub doc: &'static str,
    /// The range a control may drive the token over; all zero for kinds a
    /// slider cannot edit.
    pub min: f64,
    pub max: f64,
    pub step: f64,
    /// The themes that define this token.
    pub themes: &'static [Scheme],
}

const ALL: &[Scheme] = &[Scheme::Dark, Scheme::Light, Scheme::Skeleton];
const DARK_LIGHT: &[Scheme] = &[Scheme::Dark, Scheme::Light];

const fn spec(
    name: &'static str,
    group: TokenGroup,
    kind: TokenKind,
    doc: &'static str,
    min: f64,
    max: f64,
    step: f64,
    themes: &'static [Scheme],
) -> TokenSpec {
    TokenSpec { name, group, kind, doc, min, max, step, themes }
}

const fn color_spec(name: &'static str, group: TokenGroup, doc: &'static str, themes: &'static [Scheme]) -> TokenSpec {
    spec(name, group, TokenKind::Color, doc, 0.0, 0.0, 0.0, themes)
}

const fn length(name: &'static str, group: TokenGroup, doc: &'static str, min: f64, max: f64, step: f64) -> TokenSpec {
    spec(name, group, TokenKind::Length, doc, min, max, step, ALL)
}

const fn seconds(name: &'static str, doc: &'static str) -> TokenSpec {
    spec(name, TokenGroup::Motion, TokenKind::Seconds, doc, 0.0, 2.0, 0.05, ALL)
}

const fn ease(name: &'static str, doc: &'static str) -> TokenSpec {
    spec(name, TokenGroup::Motion, TokenKind::Ease, doc, 0.0, 0.0, 0.0, ALL)
}

const fn opacity(name: &'static str, doc: &'static str) -> TokenSpec {
    spec(name, TokenGroup::State, TokenKind::Opacity, doc, 0.0, 1.0, 0.01, ALL)
}

const fn font_size(name: &'static str, doc: &'static str) -> TokenSpec {
    spec(name, TokenGroup::Type, TokenKind::FontSize, doc, 4.0, 64.0, 0.25, ALL)
}

const fn text_style(name: &'static str, doc: &'static str) -> TokenSpec {
    spec(name, TokenGroup::Type, TokenKind::TextStyle, doc, 0.0, 0.0, 0.0, ALL)
}

const fn accent(name: &'static str, doc: &'static str) -> TokenSpec {
    color_spec(name, TokenGroup::ColorAccent, doc, ALL)
}

const fn surface(name: &'static str, doc: &'static str) -> TokenSpec {
    color_spec(name, TokenGroup::ColorSurface, doc, ALL)
}

const fn status(name: &'static str, doc: &'static str) -> TokenSpec {
    color_spec(name, TokenGroup::ColorStatus, doc, ALL)
}

/// Every token the themes define for the widget programme, plus the globals
/// and the existing ladders new widgets are built on.
pub static THEME_TOKENS: &[TokenSpec] = &[
    // The globals.
    spec("color_contrast", TokenGroup::Global, TokenKind::Factor, "Exponent on every tint and shade of the ladder; above one spreads them, below one flattens them.", 0.2, 3.0, 0.05, DARK_LIGHT),
    color_spec("color_tint", TokenGroup::Global, "Hue mixed into the app background and foreground by color_tint_amount.", DARK_LIGHT),
    spec("color_tint_amount", TokenGroup::Global, TokenKind::Factor, "How much of color_tint reaches the app background and foreground.", 0.0, 1.0, 0.01, DARK_LIGHT),
    spec("space_factor", TokenGroup::Global, TokenKind::Length, "The unit every space rung and control height is a multiple of.", 2.0, 20.0, 0.5, ALL),
    spec("corner_radius", TokenGroup::Global, TokenKind::Length, "The corner radius of the bevelled controls.", 0.0, 20.0, 0.5, ALL),
    spec("beveling", TokenGroup::Global, TokenKind::Length, "Width of the light and shadow edge on bevelled controls.", 0.0, 4.0, 0.05, ALL),
    spec("font_size_base", TokenGroup::Global, TokenKind::FontSize, "The paragraph size every other font size is offset from.", 6.0, 30.0, 0.5, ALL),
    spec("font_size_contrast", TokenGroup::Global, TokenKind::Factor, "The step between neighbouring sizes of the type ladder.", 0.0, 8.0, 0.1, DARK_LIGHT),
    // Space.
    length("space_1", TokenGroup::Space, "Half a space unit; the tightest gap.", 0.0, 80.0, 0.5),
    length("space_2", TokenGroup::Space, "One space unit; the default gap between siblings.", 0.0, 80.0, 0.5),
    length("space_3", TokenGroup::Space, "One and a half units; a group gap.", 0.0, 80.0, 0.5),
    length("space_4", TokenGroup::Space, "Two units; a section gap.", 0.0, 80.0, 0.5),
    length("space_5", TokenGroup::Space, "Three units; a panel inset.", 0.0, 80.0, 0.5),
    length("space_6", TokenGroup::Space, "Four units; a page margin.", 0.0, 80.0, 0.5),
    // Sizes.
    length("size_control_s", TokenGroup::Size, "Height of a small control.", 8.0, 120.0, 1.0),
    length("size_control_m", TokenGroup::Size, "Height of a default control.", 8.0, 120.0, 1.0),
    length("size_control_l", TokenGroup::Size, "Height of a large control; a tab is this tall.", 8.0, 120.0, 1.0),
    length("size_icon_s", TokenGroup::Size, "Side of a small icon.", 4.0, 96.0, 1.0),
    length("size_icon_m", TokenGroup::Size, "Side of a default icon.", 4.0, 96.0, 1.0),
    length("size_icon_l", TokenGroup::Size, "Side of a large icon.", 4.0, 96.0, 1.0),
    length("size_touch_target", TokenGroup::Size, "Minimum side of anything a finger has to hit.", 16.0, 96.0, 1.0),
    length("size_border", TokenGroup::Size, "Width of a standard border.", 0.0, 8.0, 0.5),
    length("size_focus_ring", TokenGroup::Size, "Width of the keyboard focus ring.", 0.0, 8.0, 0.5),
    length("size_divider", TokenGroup::Size, "Thickness of a divider line.", 0.0, 8.0, 0.5),
    // Shape.
    length("radius_none", TokenGroup::Radius, "Square corners.", 0.0, 40.0, 0.5),
    length("radius_xs", TokenGroup::Radius, "Barely rounded; chips and tags.", 0.0, 40.0, 0.5),
    length("radius_s", TokenGroup::Radius, "Small controls.", 0.0, 40.0, 0.5),
    length("radius_m", TokenGroup::Radius, "Buttons and fields.", 0.0, 40.0, 0.5),
    length("radius_l", TokenGroup::Radius, "Cards and menus.", 0.0, 40.0, 0.5),
    length("radius_xl", TokenGroup::Radius, "Dialogs and sheets.", 0.0, 40.0, 0.5),
    length("radius_full", TokenGroup::Radius, "A pill; larger than any control is tall.", 0.0, 1000.0, 1.0),
    // Elevation.
    length("elevation_1_radius", TokenGroup::Elevation, "Shadow blur of a resting card.", 0.0, 64.0, 1.0),
    length("elevation_1_offset_y", TokenGroup::Elevation, "Shadow drop of a resting card.", -32.0, 32.0, 1.0),
    length("elevation_2_radius", TokenGroup::Elevation, "Shadow blur of a raised control.", 0.0, 64.0, 1.0),
    length("elevation_2_offset_y", TokenGroup::Elevation, "Shadow drop of a raised control.", -32.0, 32.0, 1.0),
    length("elevation_3_radius", TokenGroup::Elevation, "Shadow blur of a menu or popover.", 0.0, 64.0, 1.0),
    length("elevation_3_offset_y", TokenGroup::Elevation, "Shadow drop of a menu or popover.", -32.0, 32.0, 1.0),
    length("elevation_4_radius", TokenGroup::Elevation, "Shadow blur of a dragged item.", 0.0, 64.0, 1.0),
    length("elevation_4_offset_y", TokenGroup::Elevation, "Shadow drop of a dragged item.", -32.0, 32.0, 1.0),
    length("elevation_5_radius", TokenGroup::Elevation, "Shadow blur of a dialog.", 0.0, 64.0, 1.0),
    length("elevation_5_offset_y", TokenGroup::Elevation, "Shadow drop of a dialog.", -32.0, 32.0, 1.0),
    color_spec("color_elevation_1", TokenGroup::Elevation, "Shadow colour of a resting card.", ALL),
    color_spec("color_elevation_2", TokenGroup::Elevation, "Shadow colour of a raised control.", ALL),
    color_spec("color_elevation_3", TokenGroup::Elevation, "Shadow colour of a menu or popover.", ALL),
    color_spec("color_elevation_4", TokenGroup::Elevation, "Shadow colour of a dragged item.", ALL),
    color_spec("color_elevation_5", TokenGroup::Elevation, "Shadow colour of a dialog.", ALL),
    color_spec("color_elevation_shadow", TokenGroup::Elevation, "The opaque colour the elevation shadows are tints of.", ALL),

    // Material. Zero in every shipped theme: the stylesheets turn it on.
    spec("material_level", TokenGroup::Material, TokenKind::Factor, "Surface material tier: 0 flat, 1 relief, 2 relief with rim, gloss and specular.", 0.0, 2.0, 1.0, ALL),
    spec("material_light_x", TokenGroup::Material, TokenKind::Factor, "Key light direction, x to the right of the screen.", -1.0, 1.0, 0.01, ALL),
    spec("material_light_y", TokenGroup::Material, TokenKind::Factor, "Key light direction, y down the screen.", -1.0, 1.0, 0.01, ALL),
    spec("material_light_z", TokenGroup::Material, TokenKind::Factor, "Key light direction, z out of the screen toward the viewer.", -1.0, 1.0, 0.01, ALL),
    spec("material_light_intensity", TokenGroup::Material, TokenKind::Factor, "Strength of the key light every surface shares.", 0.0, 2.0, 0.05, ALL),
    length("material_led_radius", TokenGroup::Material, "Falloff radius of an indicator light, in points.", 0.0, 64.0, 1.0),
    spec("material_led_intensity", TokenGroup::Material, TokenKind::Factor, "Brightness of an indicator light.", 0.0, 4.0, 0.05, ALL),
    length("material_bevel_width", TokenGroup::Material, "Width of the moulded shoulder, in points.", 0.0, 24.0, 0.5),
    spec("material_bevel_curve", TokenGroup::Material, TokenKind::Factor, "Shoulder profile: 0 a soft pillow, 1 a round moulded edge.", 0.0, 1.0, 0.05, ALL),
    spec("material_specular", TokenGroup::Material, TokenKind::Factor, "Strength of the specular highlight on a shoulder.", 0.0, 1.0, 0.01, ALL),
    spec("material_roughness", TokenGroup::Material, TokenKind::Factor, "How broad that highlight is; higher is rougher and duller.", 0.0, 1.0, 0.01, ALL),
    spec("material_ao", TokenGroup::Material, TokenKind::Opacity, "Contact darkening that hugs the inside edge of a surface.", 0.0, 1.0, 0.01, ALL),
    spec("material_rim", TokenGroup::Material, TokenKind::Opacity, "Brightness of the lit edge band of a raised face.", 0.0, 1.0, 0.01, ALL),
    spec("material_gloss", TokenGroup::Material, TokenKind::Opacity, "Strength of the sweep across the top of a glossy face.", 0.0, 1.0, 0.01, ALL),
    spec("material_glow", TokenGroup::Material, TokenKind::Opacity, "Strength of the emissive halo a lit surface throws.", 0.0, 1.0, 0.01, ALL),
    spec("material_ink_glow", TokenGroup::Material, TokenKind::Opacity, "How far a label or icon lifts toward the glow colour when lit.", 0.0, 1.0, 0.01, ALL),
    spec("material_ink_lift", TokenGroup::Material, TokenKind::Factor, "How far past full brightness lit ink is pushed before it clips.", 1.0, 4.0, 0.05, ALL),
    spec("material_face_gradient", TokenGroup::Material, TokenKind::Opacity, "Broad light-to-dark gradient across a whole face, separate from its shoulder.", 0.0, 1.0, 0.01, ALL),
    spec("material_hairline", TokenGroup::Material, TokenKind::Opacity, "Hard thin lit and shaded line right on the boundary, separate from the soft shoulder.", 0.0, 1.0, 0.01, ALL),
    spec("material_ao_reach", TokenGroup::Material, TokenKind::Factor, "How far the self-occlusion reaches inside, in units of the shoulder width.", 0.25, 3.0, 0.05, ALL),
    spec("material_inner_shadow", TokenGroup::Material, TokenKind::Opacity, "Strength of the shadow a surround throws across a sunken or pressed face.", 0.0, 1.0, 0.01, ALL),
    length("material_inner_radius", TokenGroup::Material, "Blur of the inner shadow along a shaded edge, in points.", 0.0, 32.0, 0.5),
    spec("material_shadow", TokenGroup::Material, TokenKind::Opacity, "Strength of the shadow a raised surface casts on its ground.", 0.0, 1.0, 0.01, ALL),
    length("material_shadow_blur", TokenGroup::Material, "Softness of that cast shadow, in points.", 0.5, 40.0, 0.5),
    spec("material_shadow_falloff", TokenGroup::Material, TokenKind::Factor, "How a cast shadow or a glow dies away: 0 linear, gone at three blur lengths; 1 exponential.", 0.0, 1.0, 0.05, ALL),
    spec("material_contact_ao", TokenGroup::Material, TokenKind::Opacity, "Tight darkening on the ground where a raised surface meets it.", 0.0, 1.0, 0.01, ALL),
    spec("material_ground_lip", TokenGroup::Material, TokenKind::Opacity, "Light-side counter-shadow, for surfaces EXTRUDED FROM the page rather than resting on it.", 0.0, 1.0, 0.01, ALL),
    spec("material_press_invert", TokenGroup::Material, TokenKind::Factor, "How far a held face dishes as well as descends: 0 stays convex, 1 fully inverts.", 0.0, 1.0, 0.01, ALL),
    length("material_raise", TokenGroup::Material, "How far a raised surface stands off its ground, in points.", 0.0, 24.0, 0.5),
    length("material_sink", TokenGroup::Material, "How far a sunken surface drops below it, in points.", 0.0, 24.0, 0.5),
    length("material_press_depth", TokenGroup::Material, "Signed change in elevation while held: past -material_raise it inverts, short of it it deepens.", -32.0, 8.0, 0.5),
    length("material_margin", TokenGroup::Material, "The margin a material control keeps between its quad and its face, where its cast shadow and glow fall, in points.", 0.0, 32.0, 0.5),
    color_spec("color_material_light", TokenGroup::Material, "The ink a lit shoulder is tinted toward.", ALL),
    color_spec("color_material_shadow", TokenGroup::Material, "The ink a shaded shoulder and the contact occlusion are tinted toward.", ALL),
    color_spec("color_material_glow", TokenGroup::Material, "The emissive ink of a lit surface, its halo and its ink.", ALL),
    // Instruments: the readout, the display window, the lamp and the meter.
    color_spec("color_screen", TokenGroup::ColorSurface, "The face of a display: the glass behind a readout and the dial of a needle meter.", ALL),
    color_spec("color_screen_ink", TokenGroup::ColorSurface, "What a display lights: segment digits, a meter's scale and its needle.", ALL),
    spec("screen_ghost", TokenGroup::State, TokenKind::Opacity, "How much of an unlit segment shows behind the lit ones, as a share of the lit ink.", 0.0, 0.3, 0.01, ALL),
    color_spec("color_lamp_off", TokenGroup::ColorStatus, "An indicator lamp that is out: the dark lens it shows instead of a hole.", ALL),
    color_spec("color_lamp_plain", TokenGroup::ColorStatus, "An indicator lamp with no intent of its own, lit.", ALL),
    spec("lamp_halo", TokenGroup::Material, TokenKind::Opacity, "The halo one device pixel outside a lit lamp, as a share of the lamp's own light; a lamp holds it at 0.45 or under.", 0.0, 0.45, 0.01, ALL),
    // Charts: a data display's ground and ink, its series and its status marks.
    surface("color_chart_ground", "The ground a chart or a dashboard is drawn on; its rows part by faint rules and bands of its ink."),
    surface("color_chart_ink", "Values, labels and headings on a chart's ground."),
    surface("color_chart_ink_dim", "Secondary labels on a chart's ground: axes, units, what is quiet."),
    accent("color_chart_1", "The first categorical series of a chart; the eight go in this order and are never blended."),
    accent("color_chart_2", "The second categorical series of a chart."),
    accent("color_chart_3", "The third categorical series of a chart."),
    accent("color_chart_4", "The fourth categorical series of a chart."),
    accent("color_chart_5", "The fifth categorical series of a chart."),
    accent("color_chart_6", "The sixth categorical series of a chart."),
    accent("color_chart_7", "The seventh categorical series of a chart."),
    accent("color_chart_8", "The eighth categorical series of a chart."),
    status("color_chart_good", "A good mark on a chart: a landing, a pass, a box that is up."),
    status("color_chart_warn", "A mark that wants a look on a chart: a long wait, a stall."),
    status("color_chart_bad", "A bad mark on a chart: a failure, a box that is down."),
    // Motion.
    seconds("motion_short_1", "Fifty milliseconds; a state layer appearing."),
    seconds("motion_short_2", "A tenth of a second; a hover or press."),
    seconds("motion_short_3", "150 milliseconds; a toggle or a selection."),
    seconds("motion_short_4", "A fifth of a second; a small element entering."),
    seconds("motion_medium_1", "A quarter second; a menu opening."),
    seconds("motion_medium_2", "300 milliseconds; a panel expanding."),
    seconds("motion_medium_3", "350 milliseconds; a sheet sliding."),
    seconds("motion_medium_4", "Two fifths of a second; a dialog entering."),
    seconds("motion_long_1", "450 milliseconds; a page transition."),
    seconds("motion_long_2", "Half a second; a large surface moving."),
    seconds("motion_long_3", "550 milliseconds; a hero element."),
    seconds("motion_long_4", "Six tenths of a second; a full-screen change."),
    seconds("motion_extra_long_1", "700 milliseconds; a staggered reveal."),
    seconds("motion_extra_long_2", "800 milliseconds; a long reveal."),
    seconds("motion_extra_long_3", "900 milliseconds; a decorative sweep."),
    seconds("motion_extra_long_4", "One second; the longest a widget may take."),
    ease("motion_ease_standard", "Ease in and out; anything that moves on screen."),
    ease("motion_ease_standard_decelerate", "Ease out only; things entering the screen."),
    ease("motion_ease_standard_accelerate", "Ease in only; things leaving the screen."),
    ease("motion_ease_emphasized_decelerate", "A strong ease out; a surface arriving with weight."),
    ease("motion_ease_emphasized_accelerate", "A strong ease in; a surface leaving with weight."),
    ease("motion_ease_linear", "No easing; progress and colour fades."),
    ease("motion_ease_spring", "Overshoots and settles; drags and snaps."),
    ease("motion_ease_bounce", "Rebounds off the value without passing it; something landing."),
    // State layers.
    opacity("state_hover_opacity", "Opacity of the state layer under a hovered control."),
    opacity("state_focus_opacity", "Opacity of the state layer under a focused control."),
    opacity("state_press_opacity", "Opacity of the state layer under a pressed control."),
    opacity("state_drag_opacity", "Opacity of the state layer under a dragged item."),
    opacity("state_disabled_content_opacity", "Opacity of the text and icon of a disabled control."),
    opacity("state_disabled_container_opacity", "Opacity of the fill of a disabled control."),
    opacity("state_scrim_opacity", "Opacity of the scrim behind a modal."),
    // Type.
    font_size("type_title_l_size", "Large title; a dialog heading."),
    font_size("type_title_m_size", "Medium title; a card heading."),
    font_size("type_title_s_size", "Small title; a list heading."),
    font_size("type_body_l_size", "Large body; long reading."),
    font_size("type_body_m_size", "Body; the paragraph size."),
    font_size("type_body_s_size", "Small body; secondary text."),
    font_size("type_label_l_size", "Large label; buttons and tabs."),
    font_size("type_label_m_size", "Medium label; chips and fields."),
    font_size("type_label_s_size", "Small label; captions and badges."),
    font_size("font_size_5", "Between H4 and the paragraph size."),
    font_size("font_size_6", "Just above the paragraph size."),
    text_style("font_title_l", "Bold at type_title_l_size."),
    text_style("font_title_m", "Bold at type_title_m_size."),
    text_style("font_title_s", "Bold at type_title_s_size."),
    text_style("font_body_l", "Regular at type_body_l_size."),
    text_style("font_body_m", "Regular at type_body_m_size."),
    text_style("font_body_s", "Regular at type_body_s_size."),
    text_style("font_label_l", "Bold at type_label_l_size."),
    text_style("font_label_m", "Bold at type_label_m_size."),
    text_style("font_label_s", "Bold at type_label_s_size."),
    // Accent roles.
    accent("color_primary", "The brand colour; filled buttons and active states."),
    accent("color_on_primary", "Text and icons on color_primary."),
    accent("color_primary_container", "A soft tint of the brand colour for prominent containers."),
    accent("color_on_primary_container", "Text and icons on color_primary_container."),
    accent("color_secondary", "A quieter accent for less prominent controls."),
    accent("color_on_secondary", "Text and icons on color_secondary."),
    accent("color_secondary_container", "A soft tint of the secondary accent."),
    accent("color_on_secondary_container", "Text and icons on color_secondary_container."),
    accent("color_tertiary", "A contrasting accent for highlights and balance."),
    accent("color_on_tertiary", "Text and icons on color_tertiary."),
    accent("color_tertiary_container", "A soft tint of the tertiary accent."),
    accent("color_on_tertiary_container", "Text and icons on color_tertiary_container."),
    accent("color_error", "Errors and destructive actions."),
    accent("color_on_error", "Text and icons on color_error."),
    accent("color_error_container", "A soft tint for error messages and fields."),
    accent("color_on_error_container", "Text and icons on color_error_container."),
    accent("color_warning", "Warnings and things that need attention."),
    accent("color_on_warning", "Text and icons on color_warning."),
    accent("color_warning_container", "A soft tint for warning messages."),
    accent("color_on_warning_container", "Text and icons on color_warning_container."),
    accent("color_success", "Success and completion."),
    accent("color_on_success", "Text and icons on color_success."),
    accent("color_success_container", "A soft tint for success messages."),
    accent("color_on_success_container", "Text and icons on color_success_container."),
    accent("color_info", "Neutral information."),
    accent("color_on_info", "Text and icons on color_info."),
    accent("color_info_container", "A soft tint for informational messages."),
    accent("color_on_info_container", "Text and icons on color_info_container."),
    accent("color_inverse_primary", "The primary of the opposite scheme, for accents on an inverse surface."),
    accent("color_scrim", "The opaque colour a modal scrim is a tint of."),
    // Surfaces and outlines.
    surface("color_surface", "The page background."),
    surface("color_surface_container", "The default container fill."),
    surface("color_surface_container_low", "A container between the page and the default fill."),
    surface("color_surface_container_high", "A container lifted above the default fill."),
    surface("color_surface_container_highest", "The most lifted container."),
    surface("color_surface_container_lowest", "The most recessed container."),
    surface("color_surface_dim", "A dimmed page, behind a scrim."),
    surface("color_surface_bright", "The brightest surface."),
    surface("color_on_surface", "Text and icons on any surface."),
    surface("color_on_surface_variant", "Secondary text and icons on any surface."),
    surface("color_outline", "Borders that must be seen."),
    surface("color_outline_variant", "Decorative borders and dividers."),
    surface("color_inverse_surface", "A surface of the opposite scheme, for snackbars and tooltips."),
    surface("color_inverse_on_surface", "Text and icons on color_inverse_surface."),
    surface("color_placeholder", "The block a loading placeholder is drawn in."),
    surface("color_placeholder_hl", "The sheen that sweeps a loading placeholder."),
    surface("color_opaque_u_1", "First opaque step up from the foreground."),
    surface("color_opaque_u_2", "Second opaque step up from the foreground."),
    surface("color_opaque_u_3", "Third opaque step up from the foreground."),
    surface("color_opaque_u_4", "Fourth opaque step up from the foreground."),
    surface("color_opaque_u_5", "Fifth opaque step up from the foreground."),
    surface("color_opaque_u_6", "Sixth opaque step up from the foreground."),
    surface("color_opaque_d_1", "First opaque step down from the foreground."),
    surface("color_opaque_d_2", "Second opaque step down from the foreground."),
    surface("color_opaque_d_3", "Third opaque step down from the foreground."),
    surface("color_opaque_d_4", "Fourth opaque step down from the foreground."),
    surface("color_opaque_d_5", "Fifth opaque step down from the foreground."),
    // Status.
    status("color_presence_online", "A presence dot for someone available."),
    status("color_presence_away", "A presence dot for someone away."),
    status("color_presence_busy", "A presence dot for someone busy."),
    status("color_presence_offline", "A presence dot for someone offline."),
    status("color_high", "The historic high-severity colour."),
    status("color_mid", "The historic mid-severity colour."),
    status("color_low", "The historic low-severity colour."),
    status("color_panic", "The historic panic colour."),
    status("color_icon_wait", "The icon colour while waiting."),
    status("color_icon_panic", "The icon colour of a panic."),
];

/// The registered token of that name, if any.
pub fn token_spec(name: &str) -> Option<&'static TokenSpec> {
    THEME_TOKENS.iter().find(|t| t.name == name)
}

/// The colour `mod.theme.<role>` holds in this VM, if it holds one: what an
/// app's Rust-side drawing (a shader uniform, a pass clear colour) reads the
/// system theme by. Read it again after every style reload; a theme change
/// re-runs the app's `script_mod`, and with it every token.
pub fn color(vm: &mut crate::ScriptVm, role: &str) -> Option<crate::Vec4f> {
    let theme = vm.module(crate::id!(theme));
    vm.value(theme, crate::LiveId::from_str(role)).as_color().map(crate::Vec4f::from_u32)
}

/// How the secondary and tertiary families stand to the primary on the hue
/// circle: two offsets in degrees, and nothing else.
///
/// A harmony is not a second rule. The rule takes one hue per family and
/// brings its own saturation and lightness, so a colour scheme out of a book
/// comes down to where the other two hues sit, and the families that come out
/// are as readable as the house ones because they ARE the house ones, turned.
///
/// There is no tetradic. Four hues want four brand families and `ColorRoles`
/// has three; a tetrad with one corner left out is a split scheme that does
/// not say so.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Harmony {
    /// The library's own: the secondary a step round from the primary and the
    /// tertiary most of the way across, +30 and -150. It is a neighbour and a
    /// near opposite, which is no scheme a book names, and it is the default
    /// because it is what every theme file was generated with.
    #[default]
    House,
    /// One hue for all three. The families still differ, by the share of the
    /// saturation each keeps.
    Single,
    /// A neighbour on either side: +30 and -30.
    Analogous,
    /// The opposite hue, +180, for the tertiary, which is the family a theme
    /// uses for contrast. The secondary stays on the primary's hue: a
    /// complementary scheme has two hues in it, and the quieter accent is a
    /// quieter version of the first rather than a third colour from nowhere.
    Complementary,
    /// Either side of the opposite: +150 and -150.
    Split,
    /// Three hues evenly round the circle: +120 and -120.
    Triadic,
}

impl Harmony {
    pub const ALL: [Harmony; 6] = [
        Harmony::House,
        Harmony::Single,
        Harmony::Analogous,
        Harmony::Complementary,
        Harmony::Split,
        Harmony::Triadic,
    ];

    /// What a picker shows.
    ///
    /// [`Harmony::House`] is shown as "Default" and not under its own name: a
    /// person reading a list of schemes wants to know which one they get for
    /// doing nothing, and "house" is a word about where the offsets came from
    /// rather than about what the entry does. The variant keeps its name,
    /// because inside the library that is still what it is.
    pub fn label(self) -> &'static str {
        match self {
            Harmony::House => "Default",
            Harmony::Single => "Single hue",
            Harmony::Analogous => "Analogous",
            Harmony::Complementary => "Complementary",
            Harmony::Split => "Split",
            Harmony::Triadic => "Triadic",
        }
    }

    /// How far the secondary and the tertiary hue sit from the primary, in
    /// degrees. Either may leave 0..360; `hsl_to_rgb` wraps it.
    pub fn offsets(self) -> (f64, f64) {
        match self {
            Harmony::House => (30.0, -150.0),
            Harmony::Single => (0.0, 0.0),
            Harmony::Analogous => (30.0, -30.0),
            Harmony::Complementary => (0.0, 180.0),
            Harmony::Split => (150.0, -150.0),
            Harmony::Triadic => (120.0, -120.0),
        }
    }
}

/// The colours a palette is grown from. Only `primary` is required; every
/// other seed defaults to a rotation of it or a fixed intent hue.
///
/// `harmony` says which rotation. It is a field and not a pair of seed
/// colours worked out ahead of time, because a colour cannot carry a hue
/// exactly: eight bits a channel put the nearest colour to a hue up to an
/// eighth of a degree off it, and a triad that is 119.9 degrees on one side
/// is a different palette from the one that was asked for, by a step on some
/// channel somewhere. A seed named outright still wins over the harmony, as
/// it won over the fixed rotation before there was a choice.
///
/// `neutral` is what the grounds lean toward, and it says how far by how much
/// colour it has in it: a grey, or none, leaves the page as the theme file
/// has it. See `ground_tint`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeedColors {
    pub primary: u32,
    pub secondary: Option<u32>,
    pub tertiary: Option<u32>,
    pub neutral: Option<u32>,
    pub error: Option<u32>,
    pub harmony: Harmony,
}

impl SeedColors {
    /// The library's own seed: `color_makepad`.
    pub const HOUSE: SeedColors = SeedColors {
        primary: 0xFF5C39FF,
        secondary: None,
        tertiary: None,
        neutral: None,
        error: None,
        harmony: Harmony::House,
    };

    /// A seed from the one colour somebody likes and the scheme the other two
    /// families are to stand to it in. The alpha is dropped: a seed is read
    /// for its hue, and a role is drawn solid.
    ///
    /// The house colour in the house harmony is `HOUSE`, field for field, so
    /// a builder that starts there starts on the theme the library ships.
    pub fn from_favourite(favourite: u32, harmony: Harmony) -> SeedColors {
        SeedColors { primary: favourite | 0xFF, harmony, ..SeedColors::HOUSE }
    }

    /// The same seed with its grounds leaning toward `neutral`.
    pub fn with_neutral(self, neutral: Option<u32>) -> SeedColors {
        SeedColors { neutral, ..self }
    }
}

/// One accent family: the colour, what is drawn on it, its container tint
/// and what is drawn on that.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RoleFamily {
    pub base: u32,
    pub on_base: u32,
    pub container: u32,
    pub on_container: u32,
}

/// The accent roles of one scheme.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColorRoles {
    pub primary: RoleFamily,
    pub secondary: RoleFamily,
    pub tertiary: RoleFamily,
    pub error: RoleFamily,
    pub warning: RoleFamily,
    pub success: RoleFamily,
    pub info: RoleFamily,
    pub inverse_primary: u32,
}

const FAMILY_NAMES: [&str; 7] = ["primary", "secondary", "tertiary", "error", "warning", "success", "info"];

impl ColorRoles {
    fn families(&self) -> [&RoleFamily; 7] {
        [&self.primary, &self.secondary, &self.tertiary, &self.error, &self.warning, &self.success, &self.info]
    }

    /// Every role as `(theme key, rgba)`, in the order the theme files list
    /// them: the four members of each family, then `color_inverse_primary`.
    pub fn entries(&self) -> Vec<(&'static str, u32)> {
        let mut out = Vec::with_capacity(29);
        for (name, family) in FAMILY_NAMES.iter().zip(self.families()) {
            out.push((role_key(name, ""), family.base));
            out.push((role_key(name, "on_"), family.on_base));
            out.push((role_key(name, "container"), family.container));
            out.push((role_key(name, "on_container"), family.on_container));
        }
        out.push(("color_inverse_primary", self.inverse_primary));
        out
    }
}

/// The theme key of one role member, as a static string so `entries` can
/// hand out `&'static str`.
fn role_key(family: &str, member: &str) -> &'static str {
    const KEYS: [[&str; 4]; 7] = [
        ["color_primary", "color_on_primary", "color_primary_container", "color_on_primary_container"],
        ["color_secondary", "color_on_secondary", "color_secondary_container", "color_on_secondary_container"],
        ["color_tertiary", "color_on_tertiary", "color_tertiary_container", "color_on_tertiary_container"],
        ["color_error", "color_on_error", "color_error_container", "color_on_error_container"],
        ["color_warning", "color_on_warning", "color_warning_container", "color_on_warning_container"],
        ["color_success", "color_on_success", "color_success_container", "color_on_success_container"],
        ["color_info", "color_on_info", "color_info_container", "color_on_info_container"],
    ];
    let f = FAMILY_NAMES.iter().position(|n| *n == family).expect("a known family");
    let m = match member {
        "" => 0,
        "on_" => 1,
        "container" => 2,
        _ => 3,
    };
    KEYS[f][m]
}

/// `0xRRGGBBAA` to (hue in degrees, saturation 0..1, lightness 0..1).
pub fn rgb_to_hsl(rgba: u32) -> (f64, f64, f64) {
    let r = ((rgba >> 24) & 0xFF) as f64 / 255.0;
    let g = ((rgba >> 16) & 0xFF) as f64 / 255.0;
    let b = ((rgba >> 8) & 0xFF) as f64 / 255.0;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) / 2.0;
    if max == min {
        return (0.0, 0.0, l);
    }
    let d = max - min;
    let s = if l > 0.5 { d / (2.0 - max - min) } else { d / (max + min) };
    let h = if max == r {
        (g - b) / d + if g < b { 6.0 } else { 0.0 }
    } else if max == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    };
    (h * 60.0, s, l)
}

/// (hue in degrees, saturation 0..1, lightness 0..1) to opaque `0xRRGGBBFF`,
/// each channel rounded half away from zero.
pub fn hsl_to_rgb(h: f64, s: f64, l: f64) -> u32 {
    let h = h.rem_euclid(360.0);
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let hp = h / 60.0;
    let x = c * (1.0 - (hp.rem_euclid(2.0) - 1.0).abs());
    let (r1, g1, b1) = match hp as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = l - c / 2.0;
    let channel = |v: f64| ((v + m) * 255.0).round().clamp(0.0, 255.0) as u32;
    (channel(r1) << 24) | (channel(g1) << 16) | (channel(b1) << 8) | 0xFF
}

/// Mix two opaque colours by `t` (0 gives `a`, 1 gives `b`), per channel,
/// rounded half away from zero; the script's `mix()` on two opaque colours.
pub fn mix_rgb(a: u32, b: u32, t: f64) -> u32 {
    let ch = |shift: u32| {
        let av = ((a >> shift) & 0xFF) as f64;
        let bv = ((b >> shift) & 0xFF) as f64;
        (av + (bv - av) * t).round().clamp(0.0, 255.0) as u32
    };
    (ch(24) << 24) | (ch(16) << 16) | (ch(8) << 8) | 0xFF
}

/// The hue of the house seed, about 10.6 degrees.
pub fn seed_hue() -> f64 {
    rgb_to_hsl(SeedColors::HOUSE.primary).0
}

const WHITE: u32 = 0xFFFFFFFF;

/// A family's hue and saturation before the scheme rule is applied.
struct FamilyInput {
    hue: f64,
    sat: f64,
    /// The four intents keep a little colour in the skeleton; the three brand
    /// families lose it all.
    intent: bool,
}

/// The lightness a scheme draws a family at: its base, its container, and
/// the ink the rule reaches for first.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FamilyTargets {
    pub base: f64,
    pub container: f64,
    pub ink: f64,
}

/// The numbers the rule is run with, which were constants in it until
/// somebody wanted a palette that was not the house one.
///
/// Three of them. `brand` is how much colour the primary family carries; the
/// secondary keeps 55 percent of it and the tertiary 80, as they always did.
/// `light` and `dark` are where each scheme puts a family's base, its
/// container and its ink on the lightness axis. A scheme needs the other
/// one's numbers too and not only its own: `color_inverse_primary` is the
/// other scheme's base, and the pale colour the dark rule draws on a
/// container is the light rule's container.
///
/// None of them can make a family unreadable, whatever they are set to. The
/// rule never trusts its own targets for what is drawn ON a colour: every ink
/// goes through `readable_on`, which keeps the choice where it reads and
/// falls to black or white where it does not, and one of those two clears
/// 4.5:1 on any ground there is. So a tuning moves how a palette LOOKS and is
/// free to be wrong about it.
///
/// The skeleton takes none of this. Its brand families are greys at lightness
/// targets of their own and its intents are fixed, because a placeholder page
/// has no brand to tune.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RoleTuning {
    /// Saturation of the primary family, 0..1.
    pub brand: f64,
    pub light: FamilyTargets,
    pub dark: FamilyTargets,
}

impl RoleTuning {
    /// The numbers every theme file was generated with. `roles_from_seed` is
    /// `roles_from_seed_tuned` with these, and
    /// `the_house_roles_did_not_move` pins what comes out to what came out
    /// before there was a tuning at all.
    pub const HOUSE: RoleTuning = RoleTuning {
        brand: 0.62,
        light: FamilyTargets { base: 0.40, container: 0.90, ink: 0.12 },
        dark: FamilyTargets { base: 0.74, container: 0.30, ink: 0.18 },
    };
}

impl Default for RoleTuning {
    fn default() -> Self {
        RoleTuning::HOUSE
    }
}

/// How much of the grounds' colour a fully saturated `neutral` may ask for,
/// as the theme's `color_tint_amount`.
///
/// The theme builder no longer goes this way. A multiply over the file's
/// page can only cast a colour over the page's own grey, never make the page
/// a colour at a lightness somebody chose, so the builder writes the page
/// itself (`theme_builder::page_of`). This stays the rule for a seed that
/// names a neutral and nothing else.
///
/// Two numbers because the tint is a MULTIPLY. The theme files take the
/// page's grey and multiply it by a colour mixed this far from white, so a
/// light page -- which is nearly white -- comes out nearly that colour, and a
/// dark page comes out a dark grey with a cast. The same amount that gives a
/// dark theme a navy undertone turns a light one periwinkle from edge to
/// edge, and a page is not an accent.
pub const GROUND_TINT_DARK: f64 = 0.30;
pub const GROUND_TINT_LIGHT: f64 = 0.12;

/// The two globals that lean a theme's grounds toward a colour, as a seed
/// asks for them: `(color_tint, color_tint_amount)`. `None` where the seed
/// asks for nothing, which leaves the theme file's own -- an amount of
/// nought -- and the page exactly as it ships.
///
/// This is what `SeedColors::neutral` is for. The tint is the neutral's HUE
/// at full strength, and the amount is the neutral's SATURATION scaled into
/// what the scheme can take (`GROUND_TINT_DARK`, `GROUND_TINT_LIGHT`): the
/// theme files mix the tint in by an amount, so the strength of the colour
/// and the amount of it are one quantity said twice, and saying it once keeps
/// a washed-out neutral from also being mixed in weakly. A neutral with no
/// colour in it has no hue to lean toward, and the skeleton has no tint knob
/// at all.
///
/// The bar for "no colour" is a hundredth, far under the 0.08 the brand
/// families use, and it can be: a nearly grey neutral reports a hue that is
/// mostly rounding, but it asks for an amount in proportion, so the wrong hue
/// arrives too faint to see. A brand family has no such governor -- it brings
/// its own saturation -- which is why that bar is where it is and this one
/// is not. A slider run down toward grey fades out instead of stopping short.
///
/// The grounds are not roles and this rule does not write them. They are
/// expressions of these two globals in the theme files, so the answer goes
/// in through `theme_source_with_globals` and the whole ladder moves.
pub fn ground_tint(seed: &SeedColors, scheme: Scheme) -> Option<(u32, f64)> {
    let most = match scheme {
        Scheme::Dark => GROUND_TINT_DARK,
        Scheme::Light => GROUND_TINT_LIGHT,
        Scheme::Skeleton => return None,
    };
    let (hue, sat, _) = rgb_to_hsl(seed.neutral?);
    if sat < 0.01 {
        return None;
    }
    Some((hsl_to_rgb(hue, 1.0, 0.5), sat * most))
}

fn family_inputs(seed: &SeedColors, tuning: &RoleTuning) -> [FamilyInput; 7] {
    let hue_of = |rgba: u32| rgb_to_hsl(rgba).0;
    let primary = hue_of(seed.primary);
    // A seed with no colour in it has no hue either, and the number it
    // reports for one is nought, which is red: a style whose accent is black
    // got a family of reds. The rule takes only the hue from a seed and
    // brings its own saturation, so it has to be told when there is no hue
    // to take, and then the three brand families are greys.
    let brand = if rgb_to_hsl(seed.primary).1 < 0.08 { 0.0 } else { tuning.brand.clamp(0.0, 1.0) };
    let (second, third) = seed.harmony.offsets();
    [
        FamilyInput { hue: primary, sat: brand, intent: false },
        FamilyInput { hue: seed.secondary.map(hue_of).unwrap_or(primary + second), sat: brand * 0.55, intent: false },
        FamilyInput { hue: seed.tertiary.map(hue_of).unwrap_or(primary + third), sat: brand * 0.8, intent: false },
        FamilyInput { hue: seed.error.map(hue_of).unwrap_or(0.0), sat: 0.72, intent: true },
        FamilyInput { hue: 42.0, sat: 0.85, intent: true },
        FamilyInput { hue: 140.0, sat: 0.55, intent: true },
        FamilyInput { hue: 212.0, sat: 0.70, intent: true },
    ]
}

/// The least a colour drawn on another has to stand off it to be read as
/// text, as a ratio of their luminances.
pub const READABLE: f64 = 4.5;

/// What a graphic or a second voice needs, where body text needs
/// `READABLE`. The variant ink carries menu labels, list item detail and
/// icons; held to the body rule it would have to be as strong as the body
/// ink and would stop being a second voice at all.
pub const LEGIBLE: f64 = 3.0;

const BLACK: u32 = 0x000000FF;

/// How far two colours stand apart, 1 to 21, by the luminance each has once
/// its channels are taken out of their display curve. Alpha is ignored: a
/// role is drawn solid.
pub fn contrast(a: u32, b: u32) -> f64 {
    fn luminance(rgba: u32) -> f64 {
        let channel = |shift: u32| {
            let v = ((rgba >> shift) & 0xFF) as f64 / 255.0;
            if v <= 0.03928 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
        };
        0.2126 * channel(24) + 0.7152 * channel(16) + 0.0722 * channel(8)
    }
    let (la, lb) = (luminance(a), luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

/// An ink laid over its ground. A role's ink often carries an alpha -- the
/// dark theme's text was white at 65% -- and what a reader sees is the two
/// combined, never the ink alone. Measuring the ink by itself flatters every
/// pair it appears in.
pub fn over(ground: u32, ink: u32) -> u32 {
    let a = (ink & 0xFF) as f64 / 255.0;
    let ch = |v: u32, sh: u32| ((v >> sh) & 0xFF) as f64;
    let mixed = |sh: u32| (ch(ink, sh) * a + ch(ground, sh) * (1.0 - a)).round() as u32;
    (mixed(24) << 24) | (mixed(16) << 16) | (mixed(8) << 8) | 0xFF
}

/// How an ink really reads on a ground, its alpha included.
pub fn reads_on(ground: u32, ink: u32) -> f64 {
    contrast(ground | 0xFF, over(ground | 0xFF, ink))
}

/// The four families that mean something, and the accent, each with the
/// ink meant to be drawn on it.
pub(crate) const MEANING: &[(&str, &str)] = &[
    ("color_success", "color_on_success"),
    ("color_warning", "color_on_warning"),
    ("color_error", "color_on_error"),
    ("color_info", "color_on_info"),
    ("color_primary", "color_on_primary"),
];

/// Every rung of the surface ladder, against the body ink.
pub(crate) const SURFACES: &[(&str, &str)] = &[
    ("color_surface", "color_on_surface"),
    ("color_surface_container", "color_on_surface"),
    ("color_surface_container_low", "color_on_surface"),
    ("color_surface_container_high", "color_on_surface"),
    ("color_surface_container_highest", "color_on_surface"),
    ("color_surface_dim", "color_on_surface"),
    ("color_surface_bright", "color_on_surface"),
];

/// The same rungs against the second voice, which is held to `LEGIBLE`.
pub(crate) const VARIANTS: &[(&str, &str)] = &[
    ("color_surface", "color_on_surface_variant"),
    ("color_surface_container", "color_on_surface_variant"),
    ("color_surface_container_high", "color_on_surface_variant"),
    ("color_surface_container_highest", "color_on_surface_variant"),
];

/// The page of the opposite scheme, with the only ink there is for it.
/// A tooltip and a snackbar are the whole of it, and both carry words,
/// so it answers to the body rule like any other page. It is also the
/// one pair neither the ladder nor the derivation looks at: the ink is
/// not re-derived on a blend, so nothing but this has ever asked whether
/// the two still stand apart.
pub(crate) const INVERSE: &[(&str, &str)] =
    &[("color_inverse_surface", "color_inverse_on_surface")];

/// The loading block, on the grounds it is laid on. Nobody reads a
/// placeholder -- it is the shape of text that has not arrived -- so the
/// bar is `LEGIBLE`, the same one the library holds a graphic to, and
/// not `READABLE`.
///
/// Seven grounds and not the five rungs of the ladder. A block goes
/// wherever content is about to go, which includes the two surfaces that
/// are not rungs: `color_surface_bright`, and the lowest container, which
/// is the page a code block, a column picker and both transfer lists are
/// drawn on. They were left out of this table once and the numbers said
/// nothing about them for it -- wrongly, since the block is under the bar
/// on both in all fifteen themes, the worst showing of the seven. A ground
/// left out of this table is not a ground that passes, it is one nobody
/// has a number for.
///
/// The lowest container fails for a reason of its own on twelve of those
/// fifteen, and not for the ink's. `GROUPS` below splits the rows.
pub(crate) const PLACEHOLDERS: &[(&str, &str)] = &[
    ("color_surface", "color_placeholder"),
    ("color_surface_container", "color_placeholder"),
    ("color_surface_container_low", "color_placeholder"),
    ("color_surface_container_high", "color_placeholder"),
    ("color_surface_container_highest", "color_placeholder"),
    ("color_surface_bright", "color_placeholder"),
    ("color_surface_container_lowest", "color_placeholder"),
];

/// Whether the themes the library ships reach a group's bar today, or
/// whether the audit only prints how far off they are.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Held {
    Yes,
    NotYet,
}

/// Every table above with the bar its pairs answer to. The audit, the
/// blend sweep and the panel's own reading all read this, so a pair added
/// once is measured by all three and a pair only one of them knew about
/// cannot happen again.
///
/// The loading block is measured and not held. Its bar is `LEGIBLE`,
/// because nobody READS a placeholder -- it is the shape of text that has
/// not arrived, a graphic standing where words will be -- and not the body
/// rule. It does not reach that bar: 83 of the 105 pairs are under it, and
/// not one theme of the fifteen clears all seven grounds.
///
/// Two faults, and the 83 divide between them. 71 of the rows are the
/// INK's: the six grounds a sheet regrows, in all fifteen themes, and the
/// lowest container in the three BASE themes, where that token is the
/// theme's own value and the ground is exactly what the theme meant.
/// `color_placeholder` is `color_opaque_u_1` / `d_1`, the same source the
/// ladder rungs are mixed from and never put to the ladder the way the
/// surface inks now are, so it lands on a ground of its own colour once in
/// every base theme: the dark theme draws a #737373 block on a #737373
/// `color_surface_container_highest`, at 1.00, and there is nothing there
/// to see. The three base themes fail all seven of their rows this way.
///
/// The other 12 -- the lowest container under each of the twelve SHEETS --
/// are the GROUND's, and are a second defect that used to sit inside the
/// first one's tally. `color_surface_container_lowest` is not in
/// `DERIVED_ROLES`, so unlike the six it is never regrown from a sheet's
/// own `color_bg_app`: the audit reads #FFFFFF for it under every
/// light-based sheet, whose pages are #D4D0C8 (windows-2000), #F2F2F7
/// (ios) and #FEF7FF (android), and #4D4D4D under every dark-based one.
/// Under android-dark the six regrown grounds run #141218 to #3C3A3F and
/// this one stays at the dark base theme's #4D4D4D -- a pale slab on a
/// near-black page, and a code block (`code_block.rs`), the column picker
/// (`column_picker.rs`) and the transfer lists (`transfer.rs`) are all
/// drawn on it. No ink repairs that, and those twelve rows go on failing
/// whatever is done to `color_placeholder`.
///
/// The ground is left alone here on purpose: a row added to
/// `DERIVED_ROLES` moves shipped themes, which this change has stopped
/// doing. It is written down so that the next person starts where this
/// one finished, and so the 83 are never again read as one token's tally.
///
/// The ink is the token's to fix, in the theme files, and the bar stays
/// where a graphic's bar belongs until it is. Three things have to be
/// settled before it can be. A repair that settled none of them was
/// written here and taken out again, so they are written down instead.
///
/// One name, two roles. `Placeholder` draws this token as INK; `Media`
/// fills its frame, and the bars beside a picture that does not fit it,
/// with the same token as a GROUND. So the block `Media` shows while a
/// picture is on its way is drawn at exactly the colour of the box behind
/// it, at 1.00, in every theme -- a pair this table cannot hold, because
/// both halves of it are the one role. Split the ink from the ground
/// before moving either, and put the answer to `Media`: it draws both
/// halves at once, and a change made for the ink repaints its frame
/// whether or not that was the intent.
///
/// Bounded at BOTH ends. The seven grounds of a single theme are not one
/// colour -- the dark theme's run from #4C4C4C to #767676 -- so an ink
/// carried just far enough to clear the bar on the worst of them is well
/// past it on the page: 5.46 on the dark theme's `color_surface`, 6.52 on
/// the light theme's. `color_on_surface_variant`, the second voice, which
/// carries real words, reads 4.82 and 5.15 on those same two pages. A
/// block that out-reads the text it stands in for has stopped standing in
/// for anything.
///
/// And measured on the themes, not on a copy of them. Every number above
/// comes out of the audit below, which reads the sheets the library ships;
/// a bound held against literals pasted into a test holds for the paste.
pub(crate) const GROUPS: &[(&[(&str, &str)], f64, Held)] = &[
    (MEANING, READABLE, Held::Yes),
    (SURFACES, READABLE, Held::Yes),
    (VARIANTS, LEGIBLE, Held::Yes),
    (INVERSE, READABLE, Held::Yes),
    (PLACEHOLDERS, LEGIBLE, Held::NotYet),
];

/// Every pair the library HOLDS its own themes and sheets to, flattened, each
/// with the bar it answers to. What a mix is measured against.
///
/// The same table the audit walks and not a copy of it, which is what makes
/// the number comparable: a mix that passes here is as readable as a shipped
/// theme, and no more. A group the library only MEASURES stays out -- the
/// loading block is one of those today -- because a mix failed on it would be
/// failed for something every shipped theme fails too.
///
/// The panel kept a copy of this once. The library's audit gained the inverse
/// page a tooltip and a snackbar are drawn on, the copy gained nothing, and
/// the panel went on measuring sixteen pairs under a comment claiming
/// seventeen -- passing a mix the library would have failed, on the one pair
/// nothing else in the library ever re-derives. A test read this file's TEXT
/// to catch that happening again. There is nothing to catch now: there is one
/// table, and it is this one.
pub fn held_pairs() -> &'static [(&'static str, &'static str, f64)] {
    static HELD: std::sync::OnceLock<Vec<(&'static str, &'static str, f64)>> =
        std::sync::OnceLock::new();
    HELD.get_or_init(|| {
        GROUPS
            .iter()
            .filter(|(_, _, held)| matches!(held, Held::Yes))
            .flat_map(|(pairs, need, _)| {
                let need = *need;
                pairs.iter().map(move |(ground, ink)| (*ground, *ink, need))
            })
            .collect()
    })
}

/// The ink to draw on a ground: the one asked for where it reaches `need`,
/// and the plainer end where it does not.
pub fn ink_for(ground: u32, ink: u32, need: f64) -> u32 {
    if reads_on(ground, ink) >= need {
        ink
    } else if contrast(WHITE, ground | 0xFF) >= contrast(BLACK, ground | 0xFF) {
        WHITE
    } else {
        BLACK
    }
}

/// What to draw ON a ground, given the two ends the rule would reach for:
/// the first if it reads, the other if only that does, and failing both the
/// plainer of black and white.
///
/// The rule used to name one end and stop. That is right for a red or a
/// blue and wrong for an amber or a green, which are far brighter than a red
/// of the same lightness in the space the rule counts in: white on the
/// warning colour stood at 1.9:1. Asking the ground is the only version of
/// the rule that holds for a hue nobody has tried yet, which is what a style
/// sheet's accent is.
pub fn readable_on(ground: u32, first: u32, other: u32) -> u32 {
    if contrast(first, ground) >= READABLE {
        first
    } else if contrast(other, ground) >= READABLE {
        other
    } else if contrast(BLACK, ground) > contrast(WHITE, ground) {
        BLACK
    } else {
        WHITE
    }
}

fn light_family(hue: f64, sat: f64, tuning: &RoleTuning) -> RoleFamily {
    let at = tuning.light;
    let base = hsl_to_rgb(hue, sat, at.base);
    let container = hsl_to_rgb(hue, (sat * 1.1).min(1.0), at.container);
    let ink = hsl_to_rgb(hue, sat, at.ink);
    RoleFamily {
        base,
        on_base: readable_on(base, WHITE, ink),
        container,
        on_container: readable_on(container, ink, WHITE),
    }
}

fn dark_family(hue: f64, sat: f64, tuning: &RoleTuning) -> RoleFamily {
    let at = tuning.dark;
    let base = hsl_to_rgb(hue, sat, at.base);
    let container = hsl_to_rgb(hue, sat * 0.7, at.container);
    let ink = hsl_to_rgb(hue, sat, at.ink);
    // The pale end is the light rule's container, borrowed: the same colour
    // at the same lightness, which is why a dark container's text and a
    // light container's fill are one literal in the theme files.
    let pale = hsl_to_rgb(hue, (sat * 1.1).min(1.0), tuning.light.container);
    RoleFamily {
        base,
        on_base: readable_on(base, ink, pale),
        container,
        on_container: readable_on(container, pale, ink),
    }
}

fn skeleton_family(hue: f64, intent: bool) -> RoleFamily {
    if intent {
        // At the house targets whatever the tuning is: see `RoleTuning`.
        light_family(hue, 0.45, &RoleTuning::HOUSE)
    } else {
        RoleFamily {
            base: hsl_to_rgb(0.0, 0.0, 0.35),
            on_base: WHITE,
            container: hsl_to_rgb(0.0, 0.0, 0.80),
            on_container: hsl_to_rgb(0.0, 0.0, 0.10),
        }
    }
}

fn family_for(scheme: Scheme, input: &FamilyInput, tuning: &RoleTuning) -> RoleFamily {
    match scheme {
        Scheme::Light => light_family(input.hue, input.sat, tuning),
        Scheme::Dark => dark_family(input.hue, input.sat, tuning),
        Scheme::Skeleton => skeleton_family(input.hue, input.intent),
    }
}

/// The accent roles of a scheme grown from a seed, by the rule in the module
/// doc. `roles_for` is this with the house seed, and this is
/// `roles_from_seed_tuned` with the house numbers.
pub fn roles_from_seed(seed: &SeedColors, scheme: Scheme) -> ColorRoles {
    roles_from_seed_tuned(seed, scheme, &RoleTuning::HOUSE)
}

/// The accent roles of a scheme grown from a seed, with the rule's own
/// numbers handed in rather than taken as read: how much colour the brand
/// families carry, and where each scheme puts a family on the lightness axis.
/// See `RoleTuning` for why no setting of them can cost a palette its text.
///
/// All seven families follow the lightness targets, the four intents too: a
/// palette made brighter is brighter throughout, and a success green left at
/// the house lightness beside a primary that has moved reads as a colour from
/// another theme. Only the brand families follow `brand`. An intent keeps its
/// own saturation, because how loudly a theme says "error" is not a matter of
/// how much the person likes their favourite colour.
pub fn roles_from_seed_tuned(seed: &SeedColors, scheme: Scheme, tuning: &RoleTuning) -> ColorRoles {
    let inputs = family_inputs(seed, tuning);
    let f = |i: usize| family_for(scheme, &inputs[i], tuning);
    let inverse_primary = match scheme {
        Scheme::Light => dark_family(inputs[0].hue, inputs[0].sat, tuning).base,
        Scheme::Dark => light_family(inputs[0].hue, inputs[0].sat, tuning).base,
        Scheme::Skeleton => 0xBBBBBBFF,
    };
    // Error and warning are not drawn on the colours this rule makes for
    // them. Every theme keeps `color_error` and `color_warning` as the older
    // `color_high` and `color_mid`, so what is drawn on them has to be chosen
    // against THOSE: the dark theme's ink stood at 2.6:1 on the red that is
    // actually there, having been picked for a pink that is not.
    let on_kept = |family: RoleFamily, ground: u32| RoleFamily {
        on_base: readable_on(ground, family.on_base, if family.on_base == WHITE { BLACK } else { WHITE }),
        ..family
    };
    ColorRoles {
        primary: f(0),
        secondary: f(1),
        tertiary: f(2),
        error: on_kept(f(3), KEPT_ERROR),
        warning: on_kept(f(4), KEPT_WARNING),
        success: f(5),
        info: f(6),
        inverse_primary,
    }
}

/// One brand family grown from a colour somebody named, rather than from a
/// hue the rule brings its own saturation and lightness to.
///
/// The colour IS the base, byte for byte. Nothing here moves it -- not to
/// make it stand off a page, not for any other reason: a person who picked a
/// colour and got a different one back has been told their choice was a
/// suggestion.
///
/// It used to move. A base that did not stand `LEGIBLE` off `page` was
/// carried along the lightness axis away from the page until it did, hue and
/// saturation untouched, which meant that a colour picked close to the page
/// came back CHANGED -- and the closer somebody's taste ran to the page they
/// had chosen, the further their colour was walked from them. What has to
/// give when a colour cannot be told from the page is the PAGE, which is
/// derived anyway, and the theme builder moves it (`theme_builder::page_of`).
/// Nothing in a palette is derived from the page, so the walk left nothing
/// behind when it went.
///
/// `page` is now only what the inks are settled against, and is kept in the
/// signature because that is what it was always for as well: one of black and
/// white clears `READABLE` on any ground there is, and `readable_on` falls to
/// it.
///
/// The container and the inks follow from the base the way the rule's own
/// families do: the container at the scheme's house container lightness in
/// the base's hue, and every ink put through `readable_on`, so a family made
/// here reads exactly as well as one the rule grew. Those may move; only the
/// base is fixed.
pub fn family_from_color(scheme: Scheme, color: u32, _page: u32) -> RoleFamily {
    let color = color | 0xFF;
    let (hue, sat, _) = rgb_to_hsl(color);
    let base = color;
    let tuning = RoleTuning::HOUSE;
    match scheme {
        Scheme::Light => {
            let container = hsl_to_rgb(hue, (sat * 1.1).min(1.0), tuning.light.container);
            let ink = hsl_to_rgb(hue, sat, tuning.light.ink);
            RoleFamily {
                base,
                on_base: readable_on(base, WHITE, ink),
                container,
                on_container: readable_on(container, ink, WHITE),
            }
        }
        _ => {
            let container = hsl_to_rgb(hue, sat * 0.7, tuning.dark.container);
            let ink = hsl_to_rgb(hue, sat, tuning.dark.ink);
            let pale = hsl_to_rgb(hue, (sat * 1.1).min(1.0), tuning.light.container);
            RoleFamily {
                base,
                on_base: readable_on(base, ink, pale),
                container,
                on_container: readable_on(container, pale, ink),
            }
        }
    }
}

/// The accent roles of a scheme whose three brand families are colours
/// somebody named: each through [`family_from_color`], standing off `page`,
/// and the four intents exactly as the house rule grows them. How loudly a
/// theme says "error" is not a matter of which colours a person likes.
///
/// `color_inverse_primary` is the primary drawn for the OTHER scheme's page,
/// as the rule's own is: the named colour at the other scheme's house base
/// lightness, in its own hue and saturation.
pub fn roles_from_colors(colors: [u32; 3], scheme: Scheme, page: u32) -> ColorRoles {
    let house = roles_for(scheme);
    let (hue, sat, _) = rgb_to_hsl(colors[0] | 0xFF);
    let inverse_primary = match scheme {
        Scheme::Light => hsl_to_rgb(hue, sat, RoleTuning::HOUSE.dark.base),
        _ => hsl_to_rgb(hue, sat, RoleTuning::HOUSE.light.base),
    };
    ColorRoles {
        primary: family_from_color(scheme, colors[0], page),
        secondary: family_from_color(scheme, colors[1], page),
        tertiary: family_from_color(scheme, colors[2], page),
        inverse_primary,
        ..house
    }
}

/// `color_high` and `color_mid` as every theme file declares them, which is
/// what `color_error` and `color_warning` are in all three.
/// `error_and_warning_are_the_older_colours` holds these to the files.
pub const KEPT_ERROR: u32 = 0xCC0000FF;
pub const KEPT_WARNING: u32 = 0xFFAA00FF;

/// The accent roles the theme files carry for a scheme: the house seed
/// through the built-in rule.
pub fn roles_for(scheme: Scheme) -> ColorRoles {
    roles_from_seed(&SeedColors::HOUSE, scheme)
}

/// The skeleton theme's opaque ladder as `(theme key, rgba)`: its foreground
/// #EEEEEE mixed toward white by 0.15 / 0.25 / 0.35 / 0.5 / 0.7 / 0.8 for the
/// six steps up and toward black by 0.15 / 0.25 / 0.45 / 0.6 / 0.75 for the
/// five steps down, the same amounts dark and light use in their `mix()`
/// expressions.
pub fn skeleton_ladder() -> Vec<(&'static str, u32)> {
    const FG: u32 = 0xEEEEEEFF;
    const BLACK: u32 = 0x000000FF;
    vec![
        ("color_opaque_u_6", mix_rgb(FG, WHITE, 0.8)),
        ("color_opaque_u_5", mix_rgb(FG, WHITE, 0.7)),
        ("color_opaque_u_4", mix_rgb(FG, WHITE, 0.5)),
        ("color_opaque_u_3", mix_rgb(FG, WHITE, 0.35)),
        ("color_opaque_u_2", mix_rgb(FG, WHITE, 0.25)),
        ("color_opaque_u_1", mix_rgb(FG, WHITE, 0.15)),
        ("color_opaque_d_1", mix_rgb(FG, BLACK, 0.15)),
        ("color_opaque_d_2", mix_rgb(FG, BLACK, 0.25)),
        ("color_opaque_d_3", mix_rgb(FG, BLACK, 0.45)),
        ("color_opaque_d_4", mix_rgb(FG, BLACK, 0.6)),
        ("color_opaque_d_5", mix_rgb(FG, BLACK, 0.75)),
    ]
}

/// Where one of the library's own roles comes from in a base theme: another
/// token, or a mixture of theme colours.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RoleSource {
    Token(&'static str),
    HalfMix(&'static str, &'static str),
    Mix(&'static str, &'static str, f64),
    /// A token mixed toward white or black by an amount: the surface ladder,
    /// written against `color_fg_app` rather than against the opaque ladder
    /// it used to alias. A sheet sets `color_fg_app` and does not set the
    /// opaque ladder, so the alias left every rung above a sheet's own
    /// surfaces holding the base theme's greys.
    MixTo(&'static str, u32, f64),
}

impl RoleSource {
    /// The expression as the theme file writes it.
    pub fn expression(self) -> String {
        match self {
            RoleSource::Token(t) => format!("theme.{t}"),
            RoleSource::HalfMix(a, b) => format!("mix(theme.{a}, theme.{b}, 0.5)"),
            RoleSource::Mix(a, b, amount) => format!("mix(theme.{a}, theme.{b}, {amount})"),
            RoleSource::MixTo(t, end, amount) => {
                format!("mix(theme.{t}, {}, {amount})", if end == WHITE { "#F" } else { "#0" })
            }
        }
    }
}

/// The roles a base theme derives from older tokens, as `(role, where the
/// light theme gets it, where the dark theme gets it)`.
///
/// Written down a second time, beside the theme files that are the first,
/// because a style sheet needs it and cannot get it from them: a theme
/// derives these ONCE, when it is built, so a sheet that then changes
/// `color_bg_app` leaves `color_surface` holding the colour it replaced.
/// `the_derived_role_table_is_the_theme_files` holds the two copies together.
pub const DERIVED_ROLES: &[(&str, RoleSource, RoleSource)] = {
    use RoleSource::{HalfMix as M, Mix as B, MixTo as X, Token as T};
    &[
        ("color_surface", T("color_bg_app"), T("color_bg_app")),
        ("color_surface_container", T("color_fg_app"), T("color_fg_app")),
        ("color_surface_container_low", M("color_bg_app", "color_fg_app"), M("color_bg_app", "color_fg_app")),
        ("color_surface_container_high", X("color_fg_app", BLACK, 0.15), X("color_fg_app", WHITE, 0.08)),
        ("color_surface_container_highest", X("color_fg_app", BLACK, 0.25), X("color_fg_app", WHITE, 0.15)),
        ("color_surface_dim", X("color_fg_app", BLACK, 0.15), X("color_fg_app", BLACK, 0.25)),
        ("color_surface_bright", X("color_fg_app", WHITE, 0.35), X("color_fg_app", WHITE, 0.17)),
        ("color_outline", T("color_d_2"), T("color_u_3")),
        ("color_outline_variant", T("color_d_1"), T("color_u_15")),
        ("color_inverse_surface", T("color_opaque_d_5"), T("color_opaque_u_6")),
        ("color_inverse_on_surface", T("color_opaque_u_6"), T("color_opaque_d_5")),
        ("color_placeholder", T("color_opaque_d_1"), T("color_opaque_u_1")),
        ("color_placeholder_hl", T("color_opaque_d_2"), T("color_opaque_u_2")),
        ("prop_section_bg", B("color_surface_container", "color_surface_container_high", 0.45), B("color_surface_container", "color_surface_container_high", 0.45)),
        ("prop_field", B("prop_section_bg", "color_text", 0.11), B("prop_section_bg", "color_text", 0.11)),
        ("prop_field_hover", B("prop_section_bg", "color_text", 0.15), B("prop_section_bg", "color_text", 0.15)),
        ("prop_field_active", B("prop_section_bg", "color_text", 0.07), B("prop_section_bg", "color_text", 0.07)),
        ("prop_choice_on", X("prop_section_bg", WHITE, 0.85), B("prop_section_bg", "color_text", 0.24)),
        ("prop_fill", B("prop_field", "color_ctrl_selected", 0.2), B("prop_field", "color_ctrl_selected", 0.2)),
    ]
};

/// The token a style sheet's accent is read from. Every sheet the library
/// ships sets it, and it is the saturated one: the highlight behind a
/// selection is a pale tint in some of them, which is no seed for an accent.
pub const SHEET_ACCENT: &str = "color_ctrl_selected";

/// What the role derivation is allowed to regrow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoleGrowth {
    /// Surfaces, the inks that go on them, and the three brand families grown
    /// from `SHEET_ACCENT`. What a style sheet needs: it sets a few hundred of
    /// the older tokens and none of the roles at all.
    FromAccent,
    /// Surfaces and inks only, leaving the brand families as they stand, and
    /// putting the mix's OWN body ink to the ground rather than `color_text`.
    /// What a mix needs: every theme in it already carries a considered brand
    /// family and a considered body ink, where a sheet carries neither. The
    /// base themes' `color_ctrl_selected` is a focus BLUE that has never been
    /// their `color_primary`, so growing from it would turn a mix of two
    /// orange themes blue; and their `color_on_surface` is a decided white or
    /// black that their `color_text` is a translucent version of, so reading
    /// the ink off `color_text` would rewrite a lone theme into something
    /// that is not it.
    KeepAccent,
}

/// Keep the quiet ink as close to the theme's own as all three faces allow.
pub fn property_dim_ink(read: &mut dyn FnMut(&str) -> Option<u32>) -> Option<u32> {
    let dim = read("color_text_meta").or_else(|| read("color_on_surface_variant"))?;
    let mut text = read("color_text")?;
    let grounds = [read("prop_section_bg")?, read("prop_field")?, read("prop_choice_on")?];
    let readable = |ink| grounds.iter().all(|ground| reads_on(*ground, ink) >= READABLE);
    if readable(dim) {
        return Some(dim);
    }
    // Translucent body ink can fall short on a light theme's darker choice face.
    if !readable(text) { text |= 0xFF; }
    let (mut lo, mut hi) = (0.0, 1.0);
    // Resolve the threshold more finely than the token's eight-bit channels.
    while hi - lo > 1.0 / 65536.0 {
        let mid = (lo + hi) * 0.5;
        if readable(mix_rgba(dim, text, mid)) {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    Some(mix_rgba(dim, text, hi))
}

pub(crate) fn derive_base_property_inks(vm: &mut ScriptVm) {
    let themes = vm.module(LiveId::from_str("themes"));
    for name in ["dark", "light", "skeleton"] {
        let Some(theme) = vm.value(themes, LiveId::from_str(name)).as_object() else { continue };
        let ink = property_dim_ink(&mut |key| vm.value(theme, LiveId::from_str(key)).as_color());
        if let Some(ink) = ink {
            vm.set_value(theme, LiveId::from_str("prop_ink_dim"), crate::ScriptValue::from_color(ink));
        }
    }
}

/// The roles a theme derives from its older tokens, as `(key, rgba)` in the
/// order a theme file lists them.
///
/// `sheet_roles_script` writes these out as a script of assignments, which is
/// what a sheet needs; the equalizer folds the same answers into the overrides
/// of a derived theme object instead. One rule, two ways of spending it.
pub fn derived_roles(
    dark: bool,
    growth: RoleGrowth,
    named: &mut dyn FnMut(&str) -> bool,
    read: &mut dyn FnMut(&str) -> Option<u32>,
) -> Vec<(String, u32)> {
    let mut out: Vec<(String, u32)> = Vec::new();
    let mut ladder_top = None;
    for (role, light, dark_source) in DERIVED_ROLES {
        if named(role) {
            continue;
        }
        // Dependent roles use the sheet's newly derived surfaces.
        let mut resolved = |key: &str| out.iter().find(|(name, _)| name == key)
            .map(|(_, value)| *value).or_else(|| read(key));
        let value = match if dark { *dark_source } else { *light } {
            RoleSource::Token(t) => resolved(t),
            RoleSource::HalfMix(a, b) => match (resolved(a), resolved(b)) {
                (Some(a), Some(b)) => Some(mix_rgb(a, b, 0.5)),
                _ => None,
            },
            RoleSource::Mix(a, b, amount) => match (resolved(a), resolved(b)) {
                (Some(a), Some(b)) => Some(mix_rgba(a, b, amount)),
                _ => None,
            },
            RoleSource::MixTo(t, end, amount) => resolved(t).map(|c| mix_rgb(c | 0xFF, end, amount)),
        };
        if let Some(rgba) = value {
            if *role == "color_surface_container_high" {
                ladder_top = Some(rgba);
            }
            out.push((role.to_string(), rgba));
        }
    }
    if !named("prop_ink_dim") {
        let ink = property_dim_ink(&mut |key| out.iter().find(|(name, _)| name == key)
            .map(|(_, value)| *value).or_else(|| read(key)));
        if let Some(ink) = ink {
            out.push(("prop_ink_dim".to_string(), ink));
        }
    }
    // What is drawn ON those surfaces. A sheet chose its text colour against
    // its own flat background and never saw the ladder derived above, so the
    // choice is put to the brightest rung a widget lays text on: kept where
    // it still reads there, replaced by the plain end where it does not. The
    // second voice has no token of its own in a sheet, so what carries over
    // is the base theme's own considered value, put to the same test.
    if let Some(ground) = ladder_top.or_else(|| read("color_surface_container_high")) {
        let body = match growth {
            RoleGrowth::FromAccent => "color_text",
            RoleGrowth::KeepAccent => "color_on_surface",
        };
        for (role, source, need) in [
            ("color_on_surface", body, READABLE),
            ("color_on_surface_variant", "color_on_surface_variant", LEGIBLE),
        ] {
            if named(role) {
                continue;
            }
            if let Some(ink) = read(source) {
                out.push((role.to_string(), ink_for(ground, ink, need)));
            }
        }
    }
    if growth == RoleGrowth::FromAccent {
        if let Some(accent) = read(SHEET_ACCENT) {
            let seed = SeedColors { primary: accent | 0xFF, ..SeedColors::HOUSE };
            let scheme = if dark { Scheme::Dark } else { Scheme::Light };
            for (key, rgba) in roles_from_seed(&seed, scheme).entries() {
                let follows = ["primary", "secondary", "tertiary"].iter().any(|family| key.contains(family));
                if follows && !named(key) {
                    out.push((key.to_string(), rgba));
                }
            }
        }
    }
    // The four families that mean something keep their colours, but a sheet
    // may have set those colours itself, and what is drawn on them was chosen
    // for the base theme's: black picked for the light theme's green stood at
    // 4.2:1 on the darker green six sheets use. So the ink is asked of the
    // ground that is there now, and left alone wherever it already reads.
    for family in ["error", "warning", "success", "info"] {
        let on_key = format!("color_on_{family}");
        if named(&on_key) {
            continue;
        }
        if let (Some(ground), Some(ink)) = (read(&format!("color_{family}")), read(&on_key)) {
            let (ground, ink) = (ground | 0xFF, ink | 0xFF);
            let reads = readable_on(ground, ink, if contrast(WHITE, ground) > contrast(BLACK, ground) { WHITE } else { BLACK });
            if reads != ink {
                out.push((on_key, reads));
            }
        }
    }
    out
}

/// The script that brings the library's own roles into line with a style
/// sheet, to be run straight after the sheet's tokens.
///
/// A sheet sets a few hundred of the older tokens and none of the roles,
/// because the roles are younger than the sheets. Left alone, a widget built
/// on roles keeps the base theme's surfaces under a sheet that has changed
/// them, and lights its selection in the house accent beside buttons lit in
/// the sheet's own. So the surfaces are read again from the tokens the sheet
/// DID set, and the accent families are grown from the sheet's own accent by
/// the rule that grew the house ones — which also settles what is drawn ON
/// the accent, a colour no sheet names and one that cannot be guessed: white
/// on one sheet's navy and near black on another's lavender.
///
/// The families that mean something — error, warning, success, info — stay
/// as they are: red is an error under every style. A role the sheet names
/// for itself is the sheet's to decide and is left alone.
pub fn sheet_roles_script(sheet_theme: &str, read: &mut dyn FnMut(&str) -> Option<u32>) -> String {
    let dark = sheet_theme.contains("mod.themes.dark");
    let mut named = |key: &str| {
        sheet_theme.lines().any(|line| {
            line.trim_start()
                .strip_prefix("mod.theme.")
                .and_then(|rest| rest.strip_prefix(key))
                .is_some_and(|rest| rest.trim_start().starts_with('='))
        })
    };
    let mut out = String::new();
    for (key, rgba) in derived_roles(dark, RoleGrowth::FromAccent, &mut named, read) {
        out.push_str(&format!("mod.theme.{key} = #x{rgba:08X}\n"));
    }
    // The last statement of an evaluated script is swallowed, so a script
    // that ends on an assignment loses it. Every sheet the library ships
    // ends with this same bare `true` for the same reason. Without it the
    // final role derived here was silently the one before the sheet.
    out.push_str("true\n");
    out
}

/// Grows a scheme's accent roles from seed colours. The built-in generator is
/// the HSL rule above; a colour-science generator implements the same trait
/// and slots in without any caller changing.
pub trait RoleGenerator {
    /// `contrast` is the theme's `color_contrast` (1.0 is neutral); a
    /// generator may use it to pull the roles apart or ignore it.
    fn generate(&self, seed: &SeedColors, scheme: Scheme, contrast: f32) -> ColorRoles;
}

/// The HSL rule the theme files were generated with. Honours the seed hues
/// and ignores `contrast`, since the rule's lightness targets are fixed.
#[derive(Clone, Copy, Debug, Default)]
pub struct BuiltinRoles;

impl RoleGenerator for BuiltinRoles {
    fn generate(&self, seed: &SeedColors, scheme: Scheme, _contrast: f32) -> ColorRoles {
        roles_from_seed(seed, scheme)
    }
}

/// The same HSL rule with its numbers set by the caller: `BuiltinRoles` is
/// this at `RoleTuning::HOUSE`. It ignores `contrast` for the same reason --
/// the lightness targets are whatever the tuning says, and a second knob
/// pulling at them would be two answers to one question.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TunedRoles(pub RoleTuning);

impl RoleGenerator for TunedRoles {
    fn generate(&self, seed: &SeedColors, scheme: Scheme, _contrast: f32) -> ColorRoles {
        roles_from_seed_tuned(seed, scheme, &self.0)
    }
}

/// A token value on its way into a script: a colour, a number, or any other
/// expression written out as the script would read it.
#[derive(Clone, Debug, PartialEq)]
pub enum TokenValue {
    Color(u32),
    Num(f64),
    Raw(String),
}

impl TokenValue {
    /// The script literal: colours as `#xRRGGBBAA` (the `x` keeps a hex run
    /// that happens to contain an `e` from reading as a number), numbers with
    /// a decimal point so they stay floats, raw text verbatim.
    pub fn render(&self) -> String {
        match self {
            TokenValue::Color(c) => format!("#x{:08X}", c),
            TokenValue::Num(f) => format!("{:?}", f),
            TokenValue::Raw(s) => s.clone(),
        }
    }
}

/// A script that derives a theme from an existing one and makes it current:
/// `mod.themes.<name> = mod.themes.<base>{ k: v ... }`, then
/// `mod.theme = mod.themes.<name>`, then a bare `true`. Run it between
/// `theme_mod` and `widgets_mod`, or through a live edit, the way the
/// catalogue switches themes. This is the only sanctioned override path:
/// assigning into `mod.theme.k` mutates the shared base object for every
/// widget built from it. Overriding a derived token pins it; the tokens
/// derived from it keep their old values, since derivation happens once when
/// the base is built.
///
/// The `true` is the script's own and not the caller's to remember. The VM
/// once dropped the last statement of a body it parsed from TEXT (taken for
/// the body's trailing expression), and the last statement here is the
/// assignment that wears the theme, so a saved theme was filed and never worn.
/// The parser stores such a final assignment now (61de4a8d52); the terminator
/// stays so every script writer and its tests keep one shape, and a second
/// changes nothing.
/// A `script_eval!` body is no guide to any of this and is exempt: the macro
/// ends the code it reconstructs with a `;`, so its last statement is a
/// statement. `a_theme_module_script_wears_the_theme_it_builds` drives the VM
/// over both shapes.
pub fn theme_module_script(name: &str, base: &str, overrides: &[(String, TokenValue)]) -> String {
    let mut out = format!("mod.themes.{name} = mod.themes.{base}{{");
    for (key, value) in overrides {
        out.push(' ');
        out.push_str(key);
        out.push_str(": ");
        out.push_str(&value.render());
    }
    out.push_str(&format!(" }}\nmod.theme = mod.themes.{name}\ntrue\n"));
    out
}

/// Font styles installed on the base after its source has been evaluated.
pub const CARRIED_FONTS: [&str; 11] = [
    "font_label",
    "font_regular",
    "font_bold",
    "font_italic",
    "font_bold_italic",
    "font_regular_i18n",
    "font_bold_i18n",
    "font_italic_i18n",
    "font_bold_italic_i18n",
    "font_code",
    "font_icons",
];

/// Globals that a data-only installation may substitute into the base source.
pub const ALLOWED_INSTALL_GLOBALS: [&str; 10] = [
    "color_contrast", "color_tint", "color_tint_amount",
    "space_factor", "corner_radius", "beveling",
    "font_size_base", "font_size_contrast", "color_bg_app", "color_fg_app",
];

pub fn is_token_key(key: &str) -> bool {
    key.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Wear a theme assembled from validated scalar overrides. When a global
/// changes, rebuild the base from source so its dependent tokens change too.
pub fn theme_derived_script(
    name: &str,
    source_name: &str,
    scheme: Scheme,
    globals: &[(String, TokenValue)],
    overrides: &[(String, TokenValue)],
) -> String {
    if globals.is_empty() {
        return theme_module_script(name, scheme.theme_name(), overrides);
    }
    let source = theme_source_with_globals(source_name, scheme.source(), globals);
    let mut out = theme_script_body(&source);
    let mut carried = Vec::with_capacity(CARRIED_FONTS.len() + overrides.len());
    for font in CARRIED_FONTS {
        let from_base = format!("mod.themes.{}.{font}", scheme.theme_name());
        carried.push((font.to_string(), TokenValue::Raw(from_base)));
    }
    carried.extend_from_slice(overrides);
    out.push_str(&theme_module_script(name, source_name, &carried));
    out
}

/// A copy of a theme file with some of its top-level keys replaced by
/// literals and the theme renamed. Meant for the globals (`space_factor`,
/// `color_contrast`, ...): every expression that derives from them stays an
/// expression, so the edit genuinely re-derives the ladder, which a
/// `theme_module_script` override cannot do. A key whose value spans several
/// lines (a `mix(` or a `TextStyle{`) is replaced whole.
pub fn theme_source_with_globals(name: &str, base_file_body: &str, globals: &[(String, TokenValue)]) -> String {
    let mut out = String::with_capacity(base_file_body.len() + 64);
    let mut skipping = false;
    for line in base_file_body.lines() {
        if skipping {
            // Continuation lines of a replaced multi-line value sit deeper
            // than the key, and the value's closing brace sits level with it.
            let deeper = line.starts_with("         ");
            let closing = line.starts_with("        }");
            if deeper || closing {
                continue;
            }
            skipping = false;
        }
        let indent = line.len() - line.trim_start().len();
        if indent == 4 && line.trim_start().starts_with("mod.themes.") && line.trim_end().ends_with("= {") {
            out.push_str(&format!("    mod.themes.{name} = {{\n"));
            continue;
        }
        if let Some(rest) = line.strip_prefix("        ") {
            if !rest.starts_with(' ') {
                if let Some(colon) = rest.find(':') {
                    let key = &rest[..colon];
                    if let Some((_, value)) = globals.iter().find(|(k, _)| k == key) {
                        out.push_str(&format!("        {key}: {}\n", value.render()));
                        skipping = !rest.trim_end().ends_with('}') && (rest.ends_with('(') || rest.ends_with('{'));
                        continue;
                    }
                }
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Whether a key is one of the globals the rest of a theme derives from.
pub fn is_global_key(name: &str) -> bool {
    GLOBAL_KEYS.contains(&name)
}

/// The script inside a theme file's `script_mod! { ... }`, as text the VM
/// can be handed back: the `use` lines and the theme itself, nothing of the
/// Rust around them.
pub fn theme_script_body(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut inside = false;
    for line in source.lines() {
        if !inside {
            inside = line.starts_with("script_mod! {");
            continue;
        }
        if line == "}" {
            break;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// A base theme built again from its own source with a person's globals in
/// place of the file's, under the base's own name -- so the module's
/// `mod.theme` and a sheet's first line both land on the re-derived one.
/// Every rung is an expression of the globals, so a step in `space_factor`
/// or `font_size_base` moves the whole ladder; a pin on the one token,
/// which is all an override script can do, left every rung where it was.
pub fn theme_rederived_script(scheme: Scheme, globals: &[(String, TokenValue)]) -> String {
    let source = theme_source_with_globals(scheme.theme_name(), scheme.source(), globals);
    let mut code = theme_script_body(&source);
    // The last statement of a script is swallowed; `true` takes the fall.
    code.push_str("true\n");
    code
}

/// The eight keys everything else derives from.
const GLOBAL_KEYS: [&str; 8] = [
    "color_contrast",
    "color_tint",
    "color_tint_amount",
    "space_factor",
    "corner_radius",
    "beveling",
    "font_size_base",
    "font_size_contrast",
];

/// Which of the four sections of a theme file a key is listed under.
fn section_of(name: &str) -> usize {
    if GLOBAL_KEYS.contains(&name) {
        0
    } else if name.starts_with("color_") {
        2
    } else if name.starts_with("font_") {
        3
    } else {
        1
    }
}

/// A complete theme file body from a flat list of values: the header the
/// three in-tree files share, then every value as a literal under the section
/// its name belongs to, in the order given. Every value is a literal, so the
/// result is a snapshot: nothing in it re-derives. Inside this library the
/// first line reads `use crate::makepad_platform::*;`; an app that adopts the
/// file replaces it with `use makepad_widgets::*;`.
pub fn export_theme_source(name: &str, values: &[(String, TokenValue)]) -> String {
    const SECTIONS: [&str; 4] = ["GLOBAL PARAMETERS", "DIMENSIONS", "COLORS", "TYPOGRAPHY"];
    let mut out = String::new();
    out.push_str("use crate::makepad_platform::*;\n\nscript_mod! {\n");
    for module in ["math", "pod", "text", "turtle", "res", "animator"] {
        out.push_str(&format!("    use mod.{module}.*\n"));
    }
    out.push_str(&format!("\n    mod.themes.{name} = {{\n        let theme = me\n"));
    for (index, section) in SECTIONS.iter().enumerate() {
        out.push_str(&format!("        // {section}\n"));
        for (key, value) in values.iter().filter(|(k, _)| section_of(k) == index) {
            out.push_str(&format!("        {key}: {}\n", value.render()));
        }
        if index + 1 < SECTIONS.len() {
            out.push('\n');
        }
    }
    out.push_str("    }\n}\n");
    out
}

/// A style sheet from a flat list of values, in the shape of the ones under
/// `widgets/themes`: a first line that points `mod.theme` at the base theme
/// the sheet is written against, then one `mod.theme.<key> = <value>` a line
/// in the order given, then the bare `true` every shipped sheet ends on so
/// that the last assignment is not the statement the VM drops.
///
/// A sheet is the one place that assigns into `mod.theme` token by token, and
/// it may because of when it runs: `desktop_style::apply_theme` evaluates it
/// inside a module run, after the base themes are built and before a widget
/// template has read one of them, so there is nothing yet for the write to be
/// shared with. The same text evaluated at any other moment is the mutation
/// the module doc warns about.
///
/// Like `export_theme_source` it is a snapshot: every value is a literal and
/// nothing in it re-derives. A sheet that sets `space_factor` and stops has
/// moved one token, so a caller that means "this spacing" hands in every rung
/// the spacing came to. `assigned_keys` reads the result back.
pub fn export_sheet_source(base: Scheme, values: &[(String, TokenValue)]) -> String {
    let mut out = format!("mod.theme = mod.themes.{}\n", base.theme_name());
    for (key, value) in values {
        out.push_str(&format!("mod.theme.{key} = {}\n", value.render()));
    }
    out.push_str("true\n");
    out
}

#[cfg(test)]
#[path = "theme_tokens_tuning_tests.rs"]
mod tuning_tests;

// ---------------------------------------------------------------------------
// The theme equalizer: several themes mixed together by weight.
// ---------------------------------------------------------------------------

/// Which appearance group a theme sits in.
///
/// A mix never crosses the two. Half way between a dark theme and a light one
/// is a mid grey page with mid grey text on it: both grounds meet in the
/// middle, and so does the ink each theme chose to stand off its own ground,
/// so the pair arrives at the middle together and nothing reads. There is no
/// weighting of a dark theme and a light one that comes out legible, which is
/// why the equalizer offers one group at a time and `BlendCache::blend`
/// refuses a mix that spans both rather than quietly handing back that grey.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Appearance {
    Dark,
    Light,
}

impl Appearance {
    pub const ALL: [Appearance; 2] = [Appearance::Dark, Appearance::Light];

    pub fn label(self) -> &'static str {
        match self {
            Appearance::Dark => "Dark",
            Appearance::Light => "Light",
        }
    }
}

/// Which base theme a sheet is written against. A sheet says so in its own
/// first line -- `mod.theme = mod.themes.dark` -- and that line is also the
/// only honest source for its appearance: a sheet can be dark and carry no
/// `-dark` in its name. `None` for a sheet that names no base.
pub fn sheet_base(entry: &SheetEntry) -> Option<Scheme> {
    entry.theme.lines().find_map(|line| {
        let name = line.trim().strip_prefix("mod.theme = mod.themes.")?;
        Scheme::ALL.into_iter().find(|scheme| scheme.theme_name() == name.trim())
    })
}

/// One ingredient of a mix: a base theme, or a sheet of the catalogue, by id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlendTheme {
    Base(Scheme),
    Sheet(&'static str),
}

impl BlendTheme {
    /// Every theme the equalizer can mix, the three base themes first.
    pub fn all() -> Vec<BlendTheme> {
        let mut out: Vec<BlendTheme> = Scheme::ALL.iter().map(|s| BlendTheme::Base(*s)).collect();
        out.extend(
            crate::desktop_style::catalogue()
                .into_iter()
                .filter(|entry| sheet_base(entry).is_some())
                .map(|entry| BlendTheme::Sheet(entry.id)),
        );
        out
    }

    /// The themes of one appearance group, which is the list a mix is drawn
    /// from: a slider per entry, and nothing from the other group.
    pub fn group(appearance: Appearance) -> Vec<BlendTheme> {
        BlendTheme::all().into_iter().filter(|t| t.appearance() == appearance).collect()
    }

    /// The `mod.themes` object this theme's tokens live in: itself for a base
    /// theme, and for a sheet the theme the sheet assigns into.
    pub fn base(self) -> Scheme {
        match self {
            BlendTheme::Base(scheme) => scheme,
            BlendTheme::Sheet(id) => crate::desktop_style::find(id).and_then(sheet_base).unwrap_or(Scheme::Light),
        }
    }

    /// The group this theme mixes in.
    pub fn appearance(self) -> Appearance {
        match self {
            BlendTheme::Base(Scheme::Dark) => Appearance::Dark,
            // The skeleton is a pale placeholder page, so it belongs with the
            // light group; `the_groups_match_the_grounds` measures that off
            // the resolved themes rather than taking it on trust.
            BlendTheme::Base(_) => Appearance::Light,
            BlendTheme::Sheet(..) => {
                if self.base() == Scheme::Dark {
                    Appearance::Dark
                } else {
                    Appearance::Light
                }
            }
        }
    }

    /// The key under `mod.themes` for a base theme, and the name a sheet is
    /// loaded and installed under.
    pub fn name(self) -> String {
        match self {
            BlendTheme::Base(scheme) => scheme.theme_name().to_string(),
            BlendTheme::Sheet(id) => id.to_string(),
        }
    }

    /// A name for the control that drives this theme's weight.
    pub fn label(self) -> String {
        match self {
            BlendTheme::Base(Scheme::Dark) => "Dark".to_string(),
            BlendTheme::Base(Scheme::Light) => "Light".to_string(),
            BlendTheme::Base(Scheme::Skeleton) => "Skeleton".to_string(),
            BlendTheme::Sheet(id) => crate::desktop_style::find(id).map_or(id, |entry| entry.label).to_string(),
        }
    }
}

/// Whether averaging this token with another theme's would mean anything.
///
/// The fifteen `color_map_N` series with their eight shades each, the eight
/// `color_chart_N` series and the fourteen `color_syntax_*` keys are
/// categorical palettes: their members are
/// told apart BY hue, and which hue is which carries the meaning -- the third
/// series of a chart, a string literal, a comment. A palette half way between
/// two palettes is not a palette: every member has drifted toward every other
/// member and toward the mean of the lot, which is the one property a
/// categorical palette exists to avoid. So these are not blended at all. They
/// are taken whole from the argmax theme and read as that theme's, which is
/// 141 of the 634 tokens a theme carries. A chart's ground, inks and status
/// marks (`color_chart_ground`, `_good` ...) are not series and do blend.
pub fn is_categorical(key: &str) -> bool {
    let series = key.strip_prefix("color_chart_").is_some_and(|n| n.starts_with(|c: char| c.is_ascii_digit()));
    key.starts_with("color_map_") || key.starts_with("color_syntax_") || series
}

/// How the weights behave when one of them moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WeightMode {
    /// Every weight is its own, and the mix is `sum(w_i * T_i) / sum(w_i)`.
    /// Raising one theme leaves the others exactly where they were; what
    /// changes is their share of the total. This is adding an ingredient:
    /// turn a theme up and more of it goes in.
    Absolute,
    /// The weights always add up to `RELATIVE_TOTAL`. Raising one takes from
    /// the anchor -- the theme the mix started from -- and once the anchor is
    /// spent, from all the others in proportion to what each still holds.
    /// Lowering one hands it back to the anchor. This is a budget of a hundred
    /// parts shared out, where a theme's number IS its share of the result.
    Relative,
}

/// What a relative mix always adds up to.
pub const RELATIVE_TOTAL: f64 = 100.0;

/// Move one weight and settle the rest by the rule of the mode.
///
/// `anchor` is the theme the mix started from, which relative mode takes from
/// first; absolute mode ignores it. An index past the end is ignored.
pub fn set_weight(mode: WeightMode, weights: &mut [f64], anchor: usize, index: usize, value: f64) {
    if index >= weights.len() {
        return;
    }
    match mode {
        WeightMode::Absolute => weights[index] = value.max(0.0),
        WeightMode::Relative => relative_set(weights, anchor, index, value),
    }
}

/// Set one weight of a relative mix, keeping the total at `RELATIVE_TOTAL`.
/// The weights handed in are expected to add up to it already; `to_relative`
/// is how a mix gets there in the first place.
pub fn relative_set(weights: &mut [f64], anchor: usize, index: usize, value: f64) {
    if index >= weights.len() {
        return;
    }
    let value = value.clamp(0.0, RELATIVE_TOTAL);
    let mut owed = value - weights[index];
    weights[index] = value;
    let anchor = if anchor < weights.len() && anchor != index { Some(anchor) } else { None };
    let others: Vec<usize> = (0..weights.len()).filter(|i| *i != index && Some(*i) != anchor).collect();
    if owed > 0.0 {
        // Taking: the anchor first, and only then everything else, each in
        // proportion to what it holds.
        let anchor_first = anchor.map(|a| vec![a]).unwrap_or_default();
        owed -= take_proportionally(weights, &anchor_first, owed);
        owed -= take_proportionally(weights, &others, owed);
        // Nothing left anywhere to take: the slider cannot go that high.
        weights[index] -= owed.max(0.0);
    } else if owed < 0.0 {
        // Giving back: to the anchor, which is what a raise took from, and to
        // everything else when this slider IS the anchor.
        let group = match anchor {
            Some(a) => vec![a],
            None => others,
        };
        give_proportionally(weights, &group, -owed);
    }
    // Floating point is the enemy of a conserved total, so the sum gets the
    // last word: whatever it is out by lands on the largest weight, which is
    // always big enough to absorb it.
    let drift = RELATIVE_TOTAL - weights.iter().sum::<f64>();
    if drift != 0.0 && drift.abs() < 1e-6 {
        if let Some(at) = (0..weights.len()).max_by(|a, b| weights[*a].total_cmp(&weights[*b])) {
            weights[at] += drift;
        }
    }
}

/// A set of weights scaled to `RELATIVE_TOTAL`, which is how a relative mix
/// starts: an absolute mix carried over, or everything on the anchor when
/// nothing carries weight at all.
pub fn to_relative(weights: &[f64], anchor: usize) -> Vec<f64> {
    let total: f64 = weights.iter().map(|w| w.max(0.0)).sum();
    if total <= 0.0 {
        let mut out = vec![0.0; weights.len()];
        if let Some(w) = out.get_mut(anchor) {
            *w = RELATIVE_TOTAL;
        }
        return out;
    }
    weights.iter().map(|w| w.max(0.0) / total * RELATIVE_TOTAL).collect()
}

/// What a group has to hold between its members before it counts as holding
/// anything. Under this it is rounding, and rounding is not a ratio to share
/// a slider's worth of weight out by.
const HELD_NOTHING: f64 = 1e-9;

/// Take up to `amount` from `group` in proportion to what each member holds,
/// and report what was actually taken.
///
/// A group asked for everything it holds is left at nought exactly, and not
/// at `w - w / held * held`, which is nought give or take an ulp and as often
/// under as over. That ulp is not harmless. A theme a hair above nought is
/// still IN the mix as far as a blend can tell, and lends it whole every
/// token it alone carries; and a handful of them, some a hair under, are
/// what `give_proportionally` would next be asked to share by.
fn take_proportionally(weights: &mut [f64], group: &[usize], amount: f64) -> f64 {
    let held: f64 = group.iter().map(|i| weights[*i].max(0.0)).sum();
    if amount <= 0.0 || held <= 0.0 {
        return 0.0;
    }
    // "Everything" to within rounding: a slider run to the top asks for a
    // hundred less what it has, which is what the others hold only on paper.
    if held - amount <= HELD_NOTHING {
        for i in group {
            weights[*i] = 0.0;
        }
        return held;
    }
    for i in group {
        let has = weights[*i].max(0.0);
        weights[*i] = (has - has / held * amount).max(0.0);
    }
    amount
}

/// Hand `amount` to `group` in proportion to what each member holds, or
/// evenly when the group holds nothing to speak of.
///
/// "To speak of", because a group of spent members may hold a few ulps of
/// somebody's rounding, of either sign, and a share worked out from those
/// is a share of nineteen parts in the ratio of six rounding errors: it
/// once came to 4.75 for five themes and -4.75 for the sixth, with the total
/// exactly right. Nothing held under nought is counted, and a member found
/// there is brought back to nought on the way past.
fn give_proportionally(weights: &mut [f64], group: &[usize], amount: f64) {
    if group.is_empty() || amount <= 0.0 {
        return;
    }
    let held: f64 = group.iter().map(|i| weights[*i].max(0.0)).sum();
    for i in group {
        let has = weights[*i].max(0.0);
        weights[*i] = has
            + if held > HELD_NOTHING {
                has / held * amount
            } else {
                amount / group.len() as f64
            };
    }
}

/// The weights as fractions of their total, which is what both modes actually
/// blend by: `sum(w_i * T_i) / sum(w_i)`. All zero when nothing carries
/// weight, which `BlendCache::blend` reports rather than divides by.
pub fn normalized(weights: &[f64]) -> Vec<f64> {
    let total: f64 = weights.iter().map(|w| w.max(0.0)).sum();
    if total <= 0.0 {
        return vec![0.0; weights.len()];
    }
    weights.iter().map(|w| w.max(0.0) / total).collect()
}

/// The narrowest and the widest the random curve may be.
pub const SIGMA_MIN: f64 = 0.6;
pub const SIGMA_MAX: f64 = 4.0;

/// A random mix of `n` themes: pure, seeded, and summing to one.
///
/// The weights fall off a bell from whichever theme the shuffle put first:
/// `w_k = exp(-(k / sigma)^2)`, with `k` a theme's place in a random order.
/// Sigma is itself random, log-uniform between `SIGMA_MIN` and `SIGMA_MAX`, so
/// that the CURVE is what is being randomised: a sharp sigma gives one
/// dominant theme with an influence or two behind it, a wide one gives a
/// spread of five or six. Drawing each weight independently instead gives the
/// same flat mush every time -- the mean of n independent weights concentrates
/// as n grows, so nothing ever dominates and nothing is ever nearly absent.
///
/// Pure and seeded so the same seed is the same mix, here and in a test.
pub fn random_weights(seed: u64, n: usize) -> Vec<f64> {
    if n == 0 {
        return Vec::new();
    }
    let mut state = seed;
    let sigma = SIGMA_MIN * (SIGMA_MAX / SIGMA_MIN).powf(next_unit(&mut state));
    let mut order: Vec<usize> = (0..n).collect();
    for i in (1..n).rev() {
        let j = (next_u64(&mut state) % (i as u64 + 1)) as usize;
        order.swap(i, j);
    }
    let mut out = vec![0.0; n];
    for (rank, theme) in order.iter().enumerate() {
        let k = rank as f64 / sigma;
        // Held above exp(-700), about 1e-304: past twenty themes at the
        // narrowest spread the tail would otherwise underflow to nought, and
        // a random mix drops no theme.
        out[*theme] = (-(k * k).min(700.0)).exp();
    }
    let total: f64 = out.iter().sum();
    for w in out.iter_mut() {
        *w /= total;
    }
    out
}

/// SplitMix64, so the randomiser owes nothing to a crate and nothing to the
/// clock: the same seed is the same sequence on every machine and every run.
fn next_u64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// The next draw as a number in 0..1.
fn next_unit(state: &mut u64) -> f64 {
    (next_u64(state) >> 11) as f64 / (1u64 << 53) as f64
}

/// `mix_rgb` with the alpha channel carried along.
///
/// Theme tokens are not all opaque -- the dark theme's text is white at 65
/// percent, and the whole hidden ladder is a tint -- and `mix_rgb` returns an
/// opaque colour, because the script's own `mix()` on two opaque colours is
/// what it was written for. Blending with it alone turned every translucent
/// token solid, which reads as a different theme rather than a mix of two.
pub fn mix_rgba(a: u32, b: u32, t: f64) -> u32 {
    let alpha = |v: u32| (v & 0xFF) as f64;
    let out = (alpha(a) + (alpha(b) - alpha(a)) * t).round().clamp(0.0, 255.0) as u32;
    (mix_rgb(a, b, t) & 0xFFFF_FF00) | out
}

/// A resolved token value, in the only two kinds a mix can carry.
///
/// Everything else a theme holds -- a `TextStyle`, an `Ease`, the `Inset` of
/// `mspace_1` -- has no midpoint, so it is not cached and not written: it
/// comes from the object the blend script derives from, which is the argmax
/// theme's.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BlendValue {
    Color(u32),
    Num(f64),
}

/// One theme's resolved tokens, by name.
///
/// A theme's values are not in its file: a token is an expression over other
/// tokens, a style sheet then assigns over the lot, and the answer only exists
/// once the module has been evaluated. `resolve_theme` does that, at the cost
/// of a full module reload, which is why a `BlendCache` keeps the answers.
#[derive(Clone, Debug, PartialEq)]
pub struct ThemeValues {
    pub theme: BlendTheme,
    values: BTreeMap<String, BlendValue>,
}

impl ThemeValues {
    pub fn new(theme: BlendTheme, values: BTreeMap<String, BlendValue>) -> Self {
        Self { theme, values }
    }

    pub fn get(&self, key: &str) -> Option<BlendValue> {
        self.values.get(key).copied()
    }

    pub fn color(&self, key: &str) -> Option<u32> {
        match self.get(key) {
            Some(BlendValue::Color(c)) => Some(c),
            _ => None,
        }
    }

    pub fn num(&self, key: &str) -> Option<f64> {
        match self.get(key) {
            Some(BlendValue::Num(n)) => Some(n),
            _ => None,
        }
    }

    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.values.keys().map(|k| k.as_str())
    }

    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
}

/// Why a mix could not be made.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BlendError {
    /// Every slider is at nought; there is nothing to divide by.
    NoWeight,
    /// A dark theme and a light one in the same mix. The two never blend.
    MixedAppearance(BlendTheme, BlendTheme),
    /// A theme in the mix has not been resolved into the cache yet.
    NotResolved(BlendTheme),
}

impl std::fmt::Display for BlendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BlendError::NoWeight => write!(f, "no theme in the mix carries any weight"),
            BlendError::MixedAppearance(a, b) => write!(
                f,
                "{} is {:?} and {} is {:?}; a mix never crosses the two",
                a.name(),
                a.appearance(),
                b.name(),
                b.appearance()
            ),
            BlendError::NotResolved(t) => write!(f, "{} has not been resolved into the cache", t.name()),
        }
    }
}

/// A mix, ready to apply.
///
/// One script, derived from the argmax theme's base object, pinning every
/// token the blend moved. Never a run of `mod.theme.k = v` assignments: those
/// mutate the shared base object for every widget already built from it.
///
/// The values a blend cannot carry -- the fonts, the eases, `mspace_1` -- come
/// from that base object, and only the argmax theme's sheet puts ITS versions
/// of them there, so `argmax_sheet` names the sheet to have in force when the
/// script runs. The caller's three steps:
///
/// ```ignore
/// let blend = cache.blend(&mix)?;                  // one per slider move
/// match blend.argmax_sheet() {                     // whose fonts the mix wears
///     Some(id) => install(vm, StyleSheet::named(id).unwrap()),
///     None => uninstall(vm),
/// }
/// vm.eval(/* a ScriptMod carrying */ blend.script("equalized"));
/// cx.request_script_reapply();
/// ```
#[derive(Clone, Debug, PartialEq)]
pub struct ThemeBlend {
    /// The theme with the largest weight, which lends the mix everything a
    /// blend means nothing for.
    pub argmax: BlendTheme,
    /// The `mod.themes` object the script derives from: the argmax theme's.
    pub base: Scheme,
    /// The group the whole mix came from.
    pub appearance: Appearance,
    /// Every token the script pins, in key order.
    pub overrides: Vec<(String, TokenValue)>,
}

impl ThemeBlend {
    /// The one script to evaluate. `name` is the key the derived theme is
    /// filed under in `mod.themes`; re-running with the same name replaces it.
    pub fn script(&self, name: &str) -> String {
        theme_module_script(name, self.base.theme_name(), &self.overrides)
    }

    /// The sheet to have installed when the script runs, if the argmax theme
    /// is a sheet at all.
    pub fn argmax_sheet(&self) -> Option<&'static str> {
        match self.argmax {
            BlendTheme::Sheet(id) => Some(id),
            BlendTheme::Base(_) => None,
        }
    }

    fn value(&self, key: &str) -> Option<&TokenValue> {
        self.overrides
            .binary_search_by(|(k, _)| k.as_str().cmp(key))
            .ok()
            .map(|at| &self.overrides[at].1)
    }

    /// A blended colour, for a preview or a contrast check.
    pub fn color(&self, key: &str) -> Option<u32> {
        match self.value(key) {
            Some(TokenValue::Color(c)) => Some(*c),
            _ => None,
        }
    }

    /// A blended number.
    pub fn num(&self, key: &str) -> Option<f64> {
        match self.value(key) {
            Some(TokenValue::Num(n)) => Some(*n),
            _ => None,
        }
    }
}

/// The resolved themes a mix is made from.
///
/// Resolving costs a module reload per theme, so it happens once per theme and
/// the answers are kept here; a slider move then blends from the cache and
/// touches no VM at all.
#[derive(Clone, Debug, Default)]
pub struct BlendCache {
    resolved: Vec<ThemeValues>,
}

impl BlendCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, theme: BlendTheme) -> Option<&ThemeValues> {
        self.resolved.iter().find(|v| v.theme == theme)
    }

    pub fn insert(&mut self, values: ThemeValues) {
        self.resolved.retain(|v| v.theme != values.theme);
        self.resolved.push(values);
    }

    pub fn themes(&self) -> impl Iterator<Item = BlendTheme> + '_ {
        self.resolved.iter().map(|v| v.theme)
    }

    pub fn len(&self) -> usize {
        self.resolved.len()
    }

    pub fn is_empty(&self) -> bool {
        self.resolved.is_empty()
    }

    /// Resolve every theme of `themes` that is not in the cache yet, and put
    /// the VM back the way it was found: whatever sheet was installed goes
    /// back on, and the module is reloaded, so the caller can apply a blend on
    /// top of a VM that is none the wiser.
    pub fn fill(&mut self, vm: &mut ScriptVm, themes: &[BlendTheme]) {
        let restore = crate::desktop_style::wearing(vm);
        let mut resolved_any = false;
        for theme in themes {
            if self.get(*theme).is_some() {
                continue;
            }
            let values = resolve_theme(vm, *theme);
            self.insert(values);
            resolved_any = true;
        }
        if resolved_any {
            crate::desktop_style::put_back(vm, restore);
            vm.with_reload(crate::script_mod_as_registered);
            // Fifteen resolves are fifteen module rebuilds, each leaving the
            // last behind; collect once here rather than carry them all.
            vm.gc();
        }
    }

    /// Mix the themes of `mix` by their weights.
    ///
    /// The weights need not be normalised and need not be in any mode: what is
    /// blended is `sum(w_i * T_i) / sum(w_i)` either way, and the two modes
    /// differ only in what happens to the OTHER sliders when one of them
    /// moves (see `WeightMode`). A weight of nought drops its theme out
    /// entirely, so a mix of one theme at any weight is that theme exactly,
    /// byte for byte, with no rounding anywhere.
    ///
    /// Colours mix through `mix_rgba`, numbers linearly. The categorical
    /// palettes (`is_categorical`) are not mixed at all but taken from the
    /// argmax theme. Then the library's own roles are derived again from the
    /// blended tokens, because the choices in them -- which ink goes on which
    /// ground -- are thresholds, and a threshold does not survive an average:
    /// two themes whose text reads on their own page can average into one
    /// whose does not.
    pub fn blend(&self, mix: &[(BlendTheme, f64)]) -> Result<ThemeBlend, BlendError> {
        let mut parts: Vec<(&ThemeValues, f64)> = Vec::new();
        for (theme, weight) in mix {
            if !(*weight > 0.0) {
                continue;
            }
            let values = self.get(*theme).ok_or(BlendError::NotResolved(*theme))?;
            parts.push((values, *weight));
        }
        let Some((first, _)) = parts.first().copied() else {
            return Err(BlendError::NoWeight);
        };
        let appearance = first.theme.appearance();
        for (values, _) in &parts {
            if values.theme.appearance() != appearance {
                return Err(BlendError::MixedAppearance(first.theme, values.theme));
            }
        }
        // The heaviest theme, and the FIRST of them on a tie, so that an even
        // mix does not change its mind about whose fonts it wears when the
        // list is rebuilt.
        let mut argmax = first;
        let mut best = parts[0].1;
        for (values, weight) in &parts[1..] {
            if *weight > best {
                best = *weight;
                argmax = values;
            }
        }
        let mut keys: BTreeSet<&str> = BTreeSet::new();
        for (values, _) in &parts {
            keys.extend(values.keys());
        }
        let mut blended: BTreeMap<String, BlendValue> = BTreeMap::new();
        for key in keys {
            if is_categorical(key) {
                if let Some(value) = argmax.get(key) {
                    blended.insert(key.to_string(), value);
                }
                continue;
            }
            // A running weighted mean: each theme in turn, mixed in at its
            // share of the weight so far. The first one lands whole, so one
            // ingredient is itself and nothing is rounded on the way.
            let mut acc: Option<BlendValue> = None;
            let mut total = 0.0;
            for (values, weight) in &parts {
                let Some(value) = values.get(key) else {
                    continue;
                };
                total += weight;
                let t = weight / total;
                acc = Some(match acc {
                    None => value,
                    Some(sofar) => blend_value(sofar, value, t),
                });
            }
            if let Some(value) = acc {
                blended.insert(key.to_string(), value);
            }
        }
        // The roles, off the blended tokens. The brand families are left as
        // they were blended: every ingredient already carries a considered
        // one, and the base themes' accent token is a focus blue that has
        // never been their `color_primary`. A surface rung the mix already
        // carries is left alone too: the rule that derives it is linear, so
        // blending the rung and deriving it from the blended ground are the
        // same answer -- all but the rounding, and the script's own `mix()`
        // does not round a half the way `mix_rgb` does, which put a lone dark
        // theme one step off itself on three rungs. What is always asked
        // again is the ink: which colour goes on which ground is a threshold,
        // and a threshold is exactly what does not survive an average.
        let roles = {
            let mut named = |key: &str| {
                DERIVED_ROLES.iter().any(|(role, _, _)| *role == key) && blended.contains_key(key)
            };
            let mut read = |key: &str| match blended.get(key) {
                Some(BlendValue::Color(c)) => Some(*c),
                _ => None,
            };
            derived_roles(
                appearance == Appearance::Dark,
                RoleGrowth::KeepAccent,
                &mut named,
                &mut read,
            )
        };
        for (key, rgba) in roles {
            blended.insert(key, BlendValue::Color(rgba));
        }
        let overrides = blended
            .into_iter()
            .map(|(key, value)| {
                let value = match value {
                    BlendValue::Color(c) => TokenValue::Color(c),
                    BlendValue::Num(n) => TokenValue::Num(n),
                };
                (key, value)
            })
            .collect();
        Ok(ThemeBlend {
            argmax: argmax.theme,
            base: argmax.theme.base(),
            appearance,
            overrides,
        })
    }
}

/// Two values of one token, mixed by `t`.
fn blend_value(a: BlendValue, b: BlendValue, t: f64) -> BlendValue {
    match (a, b) {
        (BlendValue::Color(a), BlendValue::Color(b)) => BlendValue::Color(mix_rgba(a, b, t)),
        (BlendValue::Num(a), BlendValue::Num(b)) => BlendValue::Num(a + (b - a) * t),
        // A key that is a colour in one theme and a number in another is not a
        // token the two share; the heavier side keeps it rather than the two
        // being forced into one kind.
        (a, b) => {
            if t >= 0.5 {
                b
            } else {
                a
            }
        }
    }
}

/// Every top-level key of a theme file: the lines at exactly eight spaces of
/// indent that open with `name:`.
pub fn theme_keys(source: &str) -> Vec<&str> {
    source
        .lines()
        .filter_map(|line| {
            let rest = line.strip_prefix("        ")?;
            let first = rest.chars().next()?;
            if !first.is_ascii_lowercase() {
                return None;
            }
            let key = &rest[..rest.find(':')?];
            if key.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_') {
                Some(key)
            } else {
                None
            }
        })
        .collect()
}

/// Every key the three theme files define between them, in file order and
/// without repeats: the tokens a mix can carry.
pub fn base_theme_keys() -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    for scheme in Scheme::ALL {
        for key in theme_keys(scheme.source()) {
            if !out.contains(&key) {
                out.push(key);
            }
        }
    }
    out
}

/// The keys a style sheet assigns, as `mod.theme.<key> = ...`. A sheet may
/// introduce a token no base theme file defines -- seventeen of them do --
/// and a mix that read only the base files would drop those on the floor.
pub fn assigned_keys(sheet_theme: &str) -> Vec<&str> {
    let mut out: Vec<&str> = Vec::new();
    for line in sheet_theme.lines() {
        let Some(rest) = line.trim_start().strip_prefix("mod.theme.") else {
            continue;
        };
        let end = rest
            .find(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'))
            .unwrap_or(rest.len());
        let (key, tail) = rest.split_at(end);
        if !key.is_empty() && tail.trim_start().starts_with('=') && !out.contains(&key) {
            out.push(key);
        }
    }
    out
}

fn read_theme_values(vm: &mut ScriptVm, theme: BlendTheme, object: ScriptObject, sheet: Option<&str>) -> ThemeValues {
    static BASE_KEYS: std::sync::OnceLock<Vec<&str>> = std::sync::OnceLock::new();
    let base = BASE_KEYS.get_or_init(base_theme_keys);
    let extra = sheet.map(assigned_keys).unwrap_or_default();
    let mut values = BTreeMap::new();
    for &key in base.iter().chain(&extra) {
        let value = vm.value(object, LiveId::from_str(key));
        if let Some(rgba) = value.as_color() {
            values.insert(key.to_owned(), BlendValue::Color(rgba));
        } else if let Some(number) = value.as_number() {
            values.insert(key.to_owned(), BlendValue::Num(number));
        }
    }
    ThemeValues { theme, values }
}

/// Resolve scalar tokens one theme per frame in a scratch VM with no application host.
pub struct ThemeResolver {
    vm: Option<Box<ScriptVmBase>>,
    initialized: bool,
    dirty_base: [bool; 3],
    pending: VecDeque<BlendTheme>,
    cache: BlendCache,
    errors: Vec<String>,
}

impl ThemeResolver {
    pub fn new(themes: Vec<BlendTheme>) -> Self {
        Self {
            vm: None,
            initialized: false,
            dirty_base: [false; 3],
            pending: themes.into(),
            cache: BlendCache::new(),
            errors: Vec::new(),
        }
    }

    pub fn is_done(&self) -> bool {
        self.pending.is_empty()
    }

    /// Number of themes still to read. Initialization has a step of its own.
    pub fn remaining(&self) -> usize {
        self.pending.len()
    }

    pub fn cache(&self) -> &BlendCache {
        &self.cache
    }

    /// Script errors from initialization and every theme resolved so far.
    pub fn errors(&self) -> &[String] {
        &self.errors
    }

    pub fn into_cache(self) -> BlendCache {
        self.cache
    }

    // Sheets can refer to named font members while constructing their styles.
    // Give the scratch VM the policy's names without registering font resources.
    fn stub_theme_fonts(vm: &mut ScriptVm, scheme: Scheme) {
        use crate::makepad_platform::id;
        let policy = crate::font_policy::FontSet::Latin.policy();
        let text = vm.module(id!(text));
        let family_proto = vm.value(text, id!(FontFamily));
        let member_proto = vm.value(text, id!(FontMember));
        let themes = vm.module(id!(themes));
        let base = vm.value(themes, LiveId::from_str(scheme.theme_name())).as_object().expect("registered base theme");
        for (chain, styles) in [
            (policy.regular, &[id!(font_regular), id!(font_label)][..]),
            (policy.bold, &[id!(font_bold)]),
            (policy.italic, &[id!(font_italic)]),
            (policy.bold_italic, &[id!(font_bold_italic)]),
            (policy.monospace, &[id!(font_code)]),
            (policy.icons, &[id!(font_icons)]),
        ] {
            let family = vm.new_with_proto(family_proto);
            let lazy = policy.lazy_chain(chain.role).iter().map(|lazy| &lazy.asset);
            for asset in chain.members.iter().chain(lazy) {
                let key = LiveId::from_str_with_lut(asset.id).unwrap_or_else(|_| LiveId::from_str(asset.id));
                let member = vm.new_with_proto(member_proto);
                vm.vec_push(family, key, member);
            }
            for &style in styles {
                let style = vm.value(base, style).as_object().expect("base font style");
                vm.set_value(style, id!(font_family), family);
            }
        }
        for (alias, style) in [
            (id!(font_regular_i18n), id!(font_regular)), (id!(font_bold_i18n), id!(font_bold)),
            (id!(font_italic_i18n), id!(font_italic)), (id!(font_bold_italic_i18n), id!(font_bold_italic)),
        ] {
            let value = vm.value(base, style);
            vm.set_value(base, alias, value);
        }
    }

    fn load_base(vm: &mut ScriptVm, scheme: Scheme) {
        match scheme {
            Scheme::Dark => crate::theme_desktop_dark::script_mod(vm),
            Scheme::Light => crate::theme_desktop_light::script_mod(vm),
            Scheme::Skeleton => crate::theme_desktop_skeleton::script_mod(vm),
        };
        Self::stub_theme_fonts(vm, scheme);
    }

    fn initialize(vm: &mut ScriptVm) {
        use crate::makepad_platform::{id, id_lut, script_args_def, NIL};
        crate::makepad_draw::turtle::script_mod(vm);
        crate::animator::script_mod(vm);
        // Font objects need their prototypes during evaluation. Token resolution
        // reads only scalar fields, so it never loads a font or creates a resource.
        let res = vm.new_module(id!(res));
        vm.add_method(res, id!(crate_resource), script_args_def!(path = NIL), |_vm, _args| NIL);
        script_eval!(vm, { mod.text = { FontFamily: {} FontMember: {} TextStyle: {} } });
        vm.new_module(id!(themes));
        for scheme in Scheme::ALL {
            Self::load_base(vm, scheme);
        }
        derive_base_property_inks(vm);
    }

    /// Initialize the VM or resolve one pending theme. Returns false once finished.
    pub fn step(&mut self) -> bool {
        if self.is_done() {
            return false;
        }
        let mut host = ScriptVmHost::new((), ());
        let bx = self.vm.take().unwrap_or_else(|| Box::new(ScriptVmBase::new()));
        let mut vm = ScriptVm { host: host.host_context(), bx };
        vm.capture_errors();
        if !self.initialized {
            Self::initialize(&mut vm);
            self.initialized = true;
        } else if let Some(theme) = self.pending.pop_front() {
            let scheme = theme.base();
            if self.dirty_base[scheme as usize] {
                Self::load_base(&mut vm, scheme);
                derive_base_property_inks(&mut vm);
                self.dirty_base[scheme as usize] = false;
            }
            let sheet = match theme {
                BlendTheme::Base(_) => None,
                BlendTheme::Sheet(id) => crate::desktop_style::StyleSheet::named(id),
            };
            let object = if let Some(sheet) = &sheet {
                let eval = |vm: &mut ScriptVm, phase: &str, code: &str| {
                    vm.eval_transient(ScriptMod::new(&sheet.resources, "theme_resolver",
                        &format!("themes/{}/{phase}.splash", sheet.name), 0, 0, code, &[]));
                };
                eval(&mut vm, "theme", &sheet.theme);
                let object = vm.module(LiveId::from_str("theme"));
                let roles = sheet_roles_script(&sheet.theme, &mut |key| vm.value(object, LiveId::from_str(key)).as_color());
                eval(&mut vm, "roles", &roles);
                self.dirty_base[scheme as usize] = true;
                object
            } else {
                let themes = vm.module(LiveId::from_str("themes"));
                vm.value(themes, LiveId::from_str(scheme.theme_name())).as_object().expect("registered base theme")
            };
            self.cache.insert(read_theme_values(&mut vm, theme, object, sheet.as_ref().map(|s| s.theme.as_str())));
        }
        let errors = vm.take_errors();
        for err in &errors {
            crate::makepad_platform::error!("ThemeResolver: {err}");
        }
        self.errors.extend(errors);
        #[cfg(test)]
        assert!(self.errors.is_empty(), "scratch theme VM errors: {:?}", self.errors);
        if !self.is_done() {
            self.vm = Some(vm.bx);
        }
        true
    }
}

/// Resolve one theme's tokens in a script VM.
///
/// Installs the sheet (or takes one off), reloads the widget module, and reads
/// every key back off `mod.theme`. The reload is not optional: a sheet assigns
/// into the base theme OBJECT, so a theme read after another one had its sheet
/// on would be wearing half of it.
pub fn resolve_theme(vm: &mut ScriptVm, theme: BlendTheme) -> ThemeValues {
    // A standing mix comes off for the duration. `theme_mod` re-emits one on
    // every run now, and a theme resolved with the mix over the top of it
    // would be filed in the cache as that theme -- wrong for the rest of the
    // run, and wrong in a way that blends a mix back into itself.
    let mix = crate::theme_mix(vm.cx_mut());
    if mix.is_some() {
        crate::set_theme_mix(vm.cx_mut(), None);
    }
    let pins = crate::theme_pins(vm.cx_mut());
    if pins.is_some() {
        crate::set_theme_pins(vm.cx_mut(), None);
    }
    let sheet = match theme {
        BlendTheme::Base(_) => {
            crate::desktop_style::uninstall(vm);
            None
        }
        BlendTheme::Sheet(id) => {
            let sheet = crate::desktop_style::StyleSheet::named(id);
            if let Some(sheet) = &sheet {
                crate::desktop_style::install(vm, sheet.clone());
            }
            sheet
        }
    };
    // With the app's families: the heap this leaves behind is the one the
    // app goes on running on.
    vm.with_reload(crate::script_mod_as_registered);
    // `theme_mod` ends a reload by pointing `mod.theme` at whichever base the
    // Cx is set to, which is the app's choice and has nothing to do with the
    // theme being asked for here. So every base says which one it is outright
    // rather than reading back what the reload happened to leave: the answer
    // is filed in a cache under the name that was asked for, and an entry
    // taken from the wrong theme stays wrong for the rest of the run. The
    // match is over `Scheme` and not over `BlendTheme` so that a fourth base
    // theme is a compile error here instead of a silent ambient answer.
    match theme {
        BlendTheme::Base(scheme) => match scheme {
            Scheme::Dark => {
                script_eval!(vm, {
                    mod.theme = mod.themes.dark
                });
            }
            Scheme::Light => {
                script_eval!(vm, {
                    mod.theme = mod.themes.light
                });
            }
            Scheme::Skeleton => {
                script_eval!(vm, {
                    mod.theme = mod.themes.skeleton
                });
            }
        },
        // A sheet's own first line moves `mod.theme` to the base it is
        // written against, and the rest of it assigns into that object, so
        // moving it again here would throw the sheet away.
        BlendTheme::Sheet(..) => {}
    }
    let object = vm.module(LiveId::from_str("theme"));
    let values = read_theme_values(vm, theme, object, sheet.as_ref().map(|s| s.theme.as_str()));
    // The mix goes back on the Cx. Not evaluated again here: the caller
    // that filled a cache reloads once at the end, and that reload re-emits
    // it. See `BlendCache::fill`.
    if mix.is_some() {
        crate::set_theme_mix(vm.cx_mut(), mix);
    }
    if pins.is_some() {
        crate::set_theme_pins(vm.cx_mut(), pins);
    }
    values
}

#[cfg(test)]
#[path = "theme_tokens_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "theme_tokens_sheet_contrast_tests.rs"]
mod sheet_contrast_tests;

#[cfg(test)]
#[path = "theme_tokens_equalizer_tests.rs"]
mod equalizer_tests;
