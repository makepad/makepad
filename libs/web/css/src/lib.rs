#![forbid(unsafe_code)]

//! CSS for the MakepadOS Web Browser: Syntax Level 3 tokenizer and parser,
//! Selectors Level 4, the cascade and computed styles.
//!
//! The crate never sees the document. A node handle implements
//! [`SelectorElement`], and [`StyleEngine::compute_style`] turns the matching
//! rules, the parent's style and the inline declarations into a
//! [`ComputedStyle`] that layout and paint read.

pub mod anim;
mod anim_lerp;
pub use anim::*;
pub mod cascade;
mod cascade_text;
mod cascade_match;
pub mod cssom;
pub use cssom::{
    css_escape, css_property_for_idl, declared_longhands, eval_supports_str, get_inline_property, serialize_computed_property,
    serialize_computed_property_with_grid, serialize_computed_property_with_grid_range,
    validate_declaration, CSS_PROP_TABLE,
};
pub mod layout_props;
mod transform;
pub mod font_units;
pub use font_units::{FaceUnitEntry, FaceUnitMetrics, FontUnitTable};
pub mod font_face;
pub use font_face::*;
pub mod charset_css;
pub use charset_css::decode_stylesheet_bytes;
pub mod tree_count;
pub use tree_count::{resolve_tree_count_fn, TreeCountCtx};
mod cascade_revert;
pub mod parser;
mod scoping;
pub use scoping::*;
mod shorthand;
mod shorthand_box;
pub mod selector;
mod selector_pseudo;
mod selector_match;
pub mod style;
mod style_defaults;
pub mod tokenizer;
pub mod ua;
pub mod values;
mod calc;
mod calc_parse_units;
mod calc_types;
mod calc_serialize;
mod calc_simplify;
mod attr;
pub use attr::substitute_keyframe_custom;
mod attr_ns;
mod values_fn;
mod if_fn;
mod color;
mod color_rcs;
mod color_mix;
mod color_serialize;
pub mod media;
mod nesting;
mod overflow_props;
mod random_fn;
mod prop_id;
pub use prop_id::computed_longhand_names;
mod registered;
pub use registered::{matches_syntax, parse_property_rule, parse_syntax, ColorScheme, Multiplier, PropertyRule, RegisterError, Registry, Syntax, SyntaxType};
mod bg_parse;
mod carousel_props;
mod multicol_props;
mod url_mod;
pub use url_mod::{parse_url_modifiers, parse_url_request, UrlCrossOrigin, UrlRequestSpec};
pub use multicol_props::{BreakInside, BreakValue, MulticolStyle};
pub use carousel_props::{PhysicalEdge, PseudoElemState, ScrollMarkerGroupMode, ScrollMarkerGroupPos};
mod container;
mod counters;
mod clip_shape;
mod effects;
mod mask;
mod mask_border;
pub use mask_border::{mask_border_add, mask_border_mix, set_mask_border};
mod gradient;
mod gradient_serialize;
pub use gradient_serialize::{CrossFade, CrossFadeItem, CrossFadeSource};
mod bloom;
mod parallel;
mod text_props;
pub mod devtools_rules;
pub use devtools_rules::{
    HotSelectorStat, MatchedDecl, MatchedRuleInfo, RuleOriginKind, SelectorProfile, SelectorProfSlot,
};
mod engine;
mod fast_hash;
mod nth_cache;
mod prepared_fast;
mod scratch;
mod media_cache;
pub use scratch::StyleScratch;
mod cssom_serialize;
mod custom_props;
pub use custom_props::Iter as CustomPropertiesIter;
mod cssom_serialize_bg;
mod cssom_serialize_fx;
pub use cssom_serialize_fx::basic_shape_css;
mod cssom_specified;
mod cssom_specified_fx;
mod extra_props;
pub mod logical;
pub mod writing_mode;
pub use logical::{EdgeGroup, LogicalProp, SizeGroup};
pub use writing_mode::{LogicalAxis, LogicalEdge, WritingMode, WritingSpace};
mod props_ext;
pub mod sizing_ext;
pub use sizing_ext::{CalcSizeBasis, CalcSizeExpr, ContainIntrinsicAxis, ImageOrientation, MarginTrim, ObjectViewBox, VisualBox};
mod align;
mod grid_shorthand;
mod grid_tracks;
#[doc(hidden)]
pub mod style_ext;

pub use bloom::AncestorBloom;
pub use cascade::{RuleSet, StyleEngine};
pub use engine::{extract_subject_keys, SubjectKey};
pub use parallel::{StyleRequest, PARALLEL_STYLE_THRESHOLD};
pub use transform::{invert_affine, map_point, mul_affine, resolve_transform_matrix, resolve_transform_matrix3d, TransformOp, TransformOrigin};
pub use layout_props::{
    AspectRatio, BackgroundClip, BorderCollapse, GridArea, GridAutoFlow,
    GridLine, JustifyItems, JustifySelf, LineName, ObjectFit, ObjectPosition, TableLayout, TrackBreadth, TrackEntry, TrackRepeat,
    TrackSize, MAX_GRID_LINE, MAX_GRID_TRACKS,
};
pub use parser::{
    parse_declaration_list, parse_inline_style, parse_media_query_list, parse_stylesheet, CssRule,
    ContainerRule, Declaration, FontFaceRule, ImportRule, Keyframe, KeyframesRule, LayerBlockRule, LayerStatementRule, MediaQueryList, MediaRule,
    ScopeRule, StyleRule, Stylesheet, SupportsRule,
};
pub use selector::{
    parse_selector_list, parse_selector_str, AttrCase, ComplexSelector, CssError, PseudoElement, RelativeSelector,
    PseudoState, SelectorElement, SelectorList, Specificity, TargetRel,
};
pub use style::{
    forms_stacking_context, AlignContent, AlignItems, AlignSelf, BackgroundImage, BackgroundPosition, BackgroundRepeat,
    BackgroundSize, BgPicture, ClipPath, ContainerType, ContentItem, Filter, Gradient, GradientShape, GradientStopSpec, LinearCorner, Hyphens, Isolation, LineClamp,
    MaskComposite, MaskMode, MaskStyle, RadialExtent, RepeatAxis, ShapeRadius, TabSize, MAX_TAB_STOP, MAX_TEXT_SHADOWS, TextOverflow, TextShadow, TextWrap, BoxShadow, BoxSizing, BoxStyle, Clear,
    ComputedStyle, Content, Cursor, CustomProperties, Direction, Display, Edges, FlexDirection,
    FlexWrap, Float, InheritedStyle, JustifyContent, LineHeight, ListStyleType, Overflow,
    OverflowWrap, PointerEvents, Position, PropId, TextAlign, TextDecorationLine, TextTransform,
    VerticalAlign, ViewportCtx, Visibility, WhiteSpace, WordBreak,
};
pub use container::{ContainerEntry, ContainerScope};
pub use counters::{counter_text, marker_text, CounterState, Quotes};
pub use tokenizer::{tokenize, Token};
pub use values::{
    parse_color, parse_color_ctx, parse_color_str, CalcNode, ColorCtx, LengthCtx, LengthOrAuto, LengthPercentage,
    NAMED_COLORS,
};

#[cfg(test)]
mod c3p2_tests;
#[cfg(test)]
mod dod_tests;
#[cfg(test)]
mod dod12a_tests;
