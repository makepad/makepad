#![forbid(unsafe_code)]

//! CSS for the MakepadOS Web Browser: Syntax Level 3 tokenizer and parser,
//! Selectors Level 4, the cascade and computed styles.
//!
//! The crate never sees the document. A node handle implements
//! [`SelectorElement`], and [`StyleEngine::compute_style`] turns the matching
//! rules, the parent's style and the inline declarations into a
//! [`ComputedStyle`] that layout and paint read.

pub mod anim;
pub use anim::*;
pub mod cascade;
pub mod cssom;
pub use cssom::{
    css_escape, css_property_for_idl, declared_longhands, eval_supports_str, get_inline_property, serialize_computed_property,
    serialize_computed_property_with_grid,
    validate_declaration, CSS_PROP_TABLE,
};
pub mod layout_props;
mod transform;
pub mod font_face;
pub use font_face::*;
pub mod parser;
mod scoping;
pub use scoping::*;
mod shorthand;
pub mod selector;
mod selector_match;
pub mod style;
pub mod tokenizer;
pub mod ua;
pub mod values;
mod calc;
mod color;
pub mod media;
mod nesting;
mod prop_id;
mod registered;
pub use registered::{matches_syntax, parse_property_rule, parse_syntax, ColorScheme, Multiplier, PropertyRule, RegisterError, Registry, Syntax, SyntaxType};
mod bg_parse;
mod container;
mod counters;
mod effects;
mod mask;
mod gradient;
mod text_props;
mod engine;
mod cssom_serialize;

pub use cascade::{RuleSet, StyleEngine};
pub use transform::{invert_affine, map_point, mul_affine, resolve_transform_matrix, resolve_transform_matrix3d, TransformOp, TransformOrigin};
pub use layout_props::{
    AspectRatio, BackgroundClip, BorderCollapse, GridArea, GridAutoFlow,
    GridLine, JustifyItems, JustifySelf, LineName, ObjectFit, ObjectPosition, TableLayout, TrackBreadth, TrackEntry, TrackRepeat,
    TrackSize, MAX_GRID_TRACKS,
};
pub use parser::{
    parse_declaration_list, parse_inline_style, parse_media_query_list, parse_stylesheet, CssRule,
    ContainerRule, Declaration, FontFaceRule, ImportRule, Keyframe, KeyframesRule, LayerBlockRule, LayerStatementRule, MediaQueryList, MediaRule,
    StyleRule, Stylesheet, SupportsRule,
};
pub use selector::{
    parse_selector_list, parse_selector_str, AttrCase, ComplexSelector, CssError, PseudoElement, RelativeSelector,
    PseudoState, SelectorElement, SelectorList, Specificity,
};
pub use style::{
    forms_stacking_context, AlignContent, AlignItems, AlignSelf, BackgroundImage, BackgroundPosition, BackgroundRepeat,
    BackgroundSize, BgPicture, ClipPath, ContainerType, ContentItem, Filter, Gradient, GradientShape, GradientStopSpec, Hyphens, Isolation, LineClamp,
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
