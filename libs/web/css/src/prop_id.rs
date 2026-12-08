//! Property ids: every longhand the cascade computes, the shorthands that
//! expand to them and the property-name aliases.

macro_rules! longhands {
    ($($variant:ident => $name:literal,)*) => {
        /// Every longhand property the cascade computes.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum PropId {
            $($variant,)*
        }

        impl PropId {
            pub fn from_name(name: &str) -> Option<PropId> {
                match name {
                    $($name => Some(PropId::$variant),)*
                    _ => None,
                }
            }

            pub fn name(self) -> &'static str {
                match self {
                    $(PropId::$variant => $name,)*
                }
            }
        }

        /// Every longhand but `direction`: what `all` sets (CSS Cascade 4 §3.2).
        const ALL_LONGHANDS: [PropId; [$(PropId::$variant,)*].len() - 1] = {
            let every = [$(PropId::$variant,)*];
            let mut out = [PropId::Color; [$(PropId::$variant,)*].len() - 1];
            let (mut i, mut j) = (0, 0);
            while i < every.len() {
                if !matches!(every[i], PropId::Direction) {
                    out[j] = every[i];
                    j += 1;
                }
                i += 1;
            }
            out
        };
    };
}

// The four sides of a group stay together, in top, right, bottom, left
// order: the cascade indexes a side as `id as usize - first as usize`.
longhands! {
    Color => "color",
    FontFamily => "font-family",
    FontSize => "font-size",
    FontWeight => "font-weight",
    FontStyle => "font-style",
    LineHeight => "line-height",
    TextAlign => "text-align",
    WhiteSpaceCollapse => "white-space-collapse",
    TextWrapMode => "text-wrap-mode",
    TextWrapStyle => "text-wrap-style",
    TextJustify => "text-justify",
    ClipRule => "clip-rule",
    ColorInterpolationFilters => "color-interpolation-filters",
    ImageRendering => "image-rendering",
    TextTransform => "text-transform",
    TextIndent => "text-indent",
    OverflowWrap => "overflow-wrap",
    WordBreak => "word-break",
    Visibility => "visibility",
    Cursor => "cursor",
    PointerEvents => "pointer-events",
    ListStyleType => "list-style-type",
    BorderCollapse => "border-collapse",
    BorderSpacingH => "border-spacing-h",
    BorderSpacingV => "border-spacing-v",
    Hyphens => "hyphens",
    ColorScheme => "color-scheme",
    LetterSpacing => "letter-spacing",
    WordSpacing => "word-spacing",
    TabSize => "tab-size",
    TextShadow => "text-shadow",
    AccentColor => "accent-color",
    CaretColor => "caret-color",
    WritingMode => "writing-mode",
    TextOrientation => "text-orientation",
    HangingPunctuation => "hanging-punctuation",
    WordSpaceTransform => "word-space-transform",
    HyphenateCharacter => "hyphenate-character",
    HyphenateLimitChars => "hyphenate-limit-chars",
    HyphenateLimitLines => "hyphenate-limit-lines",
    LineBreak => "line-break",
    TextAlignLast => "text-align-last",
    TextAlignAll => "text-align-all",
    TextSpacingTrim => "text-spacing-trim",
    TextAutospace => "text-autospace",
    TextFit => "text-fit",
    InterpolateSize => "interpolate-size",
    ImageOrientation => "image-orientation",
    ImageResolution => "image-resolution",
    CaptionSide => "caption-side",
    EmptyCells => "empty-cells",
    BlockEllipsis => "block-ellipsis",
    Direction => "direction",
    Display => "display",
    Position => "position",
    Float => "float",
    Clear => "clear",
    BoxSizing => "box-sizing",
    Width => "width",
    Height => "height",
    MinWidth => "min-width",
    MinHeight => "min-height",
    MaxWidth => "max-width",
    MaxHeight => "max-height",
    MarginTop => "margin-top",
    MarginRight => "margin-right",
    MarginBottom => "margin-bottom",
    MarginLeft => "margin-left",
    PaddingTop => "padding-top",
    PaddingRight => "padding-right",
    PaddingBottom => "padding-bottom",
    PaddingLeft => "padding-left",
    BorderTopWidth => "border-top-width",
    BorderRightWidth => "border-right-width",
    BorderBottomWidth => "border-bottom-width",
    BorderLeftWidth => "border-left-width",
    BorderTopStyle => "border-top-style",
    BorderRightStyle => "border-right-style",
    BorderBottomStyle => "border-bottom-style",
    BorderLeftStyle => "border-left-style",
    BorderTopColor => "border-top-color",
    BorderRightColor => "border-right-color",
    BorderBottomColor => "border-bottom-color",
    BorderLeftColor => "border-left-color",
    BorderTopLeftRadius => "border-top-left-radius",
    BorderTopRightRadius => "border-top-right-radius",
    BorderBottomRightRadius => "border-bottom-right-radius",
    BorderBottomLeftRadius => "border-bottom-left-radius",
    Top => "top",
    Right => "right",
    Bottom => "bottom",
    Left => "left",
    ZIndex => "z-index",
    Opacity => "opacity",
    OverflowX => "overflow-x",
    OverflowY => "overflow-y",
    BackgroundColor => "background-color",
    BackgroundImage => "background-image",
    BoxShadow => "box-shadow",
    FlexDirection => "flex-direction",
    FlexWrap => "flex-wrap",
    JustifyContent => "justify-content",
    AlignItems => "align-items",
    AlignSelf => "align-self",
    AlignContent => "align-content",
    FlexGrow => "flex-grow",
    FlexShrink => "flex-shrink",
    FlexBasis => "flex-basis",
    Order => "order",
    RowGap => "row-gap",
    ColumnGap => "column-gap",
    VerticalAlign => "vertical-align",
    TextDecorationLine => "text-decoration-line",
    TextDecorationColor => "text-decoration-color",
    GridTemplateColumns => "grid-template-columns",
    GridTemplateRows => "grid-template-rows",
    GridAutoColumns => "grid-auto-columns",
    GridAutoRows => "grid-auto-rows",
    GridAutoFlow => "grid-auto-flow",
    GridColumnStart => "grid-column-start",
    GridColumnEnd => "grid-column-end",
    GridRowStart => "grid-row-start",
    GridRowEnd => "grid-row-end",
    JustifyItems => "justify-items",
    JustifySelf => "justify-self",
    TableLayout => "table-layout",
    Transform => "transform",
    TransformOrigin => "transform-origin",
    Content => "content",
    Quotes => "quotes",
    Clip => "clip",
    TransitionProperty => "transition-property",
    TransitionDuration => "transition-duration",
    TransitionTimingFunction => "transition-timing-function",
    TransitionBehavior => "transition-behavior",
    AnimationComposition => "animation-composition",
    TransitionDelay => "transition-delay",
    AnimationName => "animation-name",
    AnimationDuration => "animation-duration",
    AnimationTimingFunction => "animation-timing-function",
    AnimationDelay => "animation-delay",
    AnimationIterationCount => "animation-iteration-count",
    AnimationDirection => "animation-direction",
    AnimationFillMode => "animation-fill-mode",
    AnimationPlayState => "animation-play-state",
    AspectRatio => "aspect-ratio",
    BackgroundClip => "background-clip",
    GridTemplateAreas => "grid-template-areas",
    ObjectFit => "object-fit",
    ObjectPosition => "object-position",
    BackgroundSize => "background-size",
    BackgroundPosition => "background-position",
    BackgroundRepeat => "background-repeat",
    BackgroundOrigin => "background-origin",
    TextOverflow => "text-overflow",
    Isolation => "isolation",
    OutlineWidth => "outline-width",
    OutlineStyle => "outline-style",
    OutlineColor => "outline-color",
    OutlineOffset => "outline-offset",
    ClipPath => "clip-path",
    Filter => "filter",
    BackdropFilter => "backdrop-filter",
    ContainerType => "container-type",
    ContainerName => "container-name",
    CounterReset => "counter-reset",
    CounterIncrement => "counter-increment",
    CounterSet => "counter-set",
    TextDecorationStyle => "text-decoration-style",
    TextDecorationThickness => "text-decoration-thickness",
    TextUnderlineOffset => "text-underline-offset",
    Translate => "translate",
    Rotate => "rotate",
    Scale => "scale",
    BackfaceVisibility => "backface-visibility",
    WillChange => "will-change",
    WebkitLineClamp => "-webkit-line-clamp",
    LineClamp => "line-clamp",
    WebkitBoxOrient => "-webkit-box-orient",
    MaskImage => "mask-image",
    MaskMode => "mask-mode",
    MaskSize => "mask-size",
    MaskPosition => "mask-position",
    MaskRepeat => "mask-repeat",
    MaskOrigin => "mask-origin",
    MaskClip => "mask-clip",
    MaskComposite => "mask-composite",
    MixBlendMode => "mix-blend-mode",
    Appearance => "appearance",
    BackgroundAttachment => "background-attachment",
    WhiteSpaceTrim => "white-space-trim",
    ReadingFlow => "reading-flow",
    TransformStyle => "transform-style",
    Contain => "contain",
    ContentVisibility => "content-visibility",
    PerspectiveOrigin => "perspective-origin",
    TransformBox => "transform-box",
    MaskType => "mask-type",
    FloodColor => "flood-color",
    LightingColor => "lighting-color",
    MarginTrim => "margin-trim",
    ContainIntrinsicWidth => "contain-intrinsic-width",
    ContainIntrinsicHeight => "contain-intrinsic-height",
    OverflowClipMargin => "overflow-clip-margin",
    ObjectViewBox => "object-view-box",
    ScrollbarGutter => "scrollbar-gutter",
    Perspective => "perspective",
    ScrollAxisLock => "scroll-axis-lock",
    ScrollTargetGroup => "scroll-target-group",
    ScrollMarkerGroup => "scroll-marker-group",
    Overlay => "overlay",
    ReadingOrder => "reading-order",
    WrapInside => "wrap-inside",
    TextGroupAlign => "text-group-align",
    GridLanesDirection => "grid-lanes-direction",
    GridLanesPack => "grid-lanes-pack",
    FitTolerance => "fit-tolerance",
    ViewTransitionName => "view-transition-name",
    ViewTransitionClass => "view-transition-class",
    ScrollbarWidth => "scrollbar-width",
    Continue => "continue",
    FlexLineCount => "flex-line-count",
    FrameSizing => "frame-sizing",
}

impl PropId {
    pub fn is_inherited(self) -> bool {
        (self as usize) <= (PropId::Direction as usize)
    }
}

/// The longhands a shorthand sets, or `None` when `name` is not a shorthand.
pub(crate) fn shorthand_longhands(name: &str) -> Option<&'static [PropId]> {
    use PropId as P;
    Some(match name {
        "-webkit-line-clamp" => &[P::WebkitLineClamp, P::Continue, P::BlockEllipsis],
        "transition" => &crate::anim::TRANSITION,
        "animation" => &crate::anim::ANIMATION,
        "margin" => &[P::MarginTop, P::MarginRight, P::MarginBottom, P::MarginLeft],
        "padding" => &[P::PaddingTop, P::PaddingRight, P::PaddingBottom, P::PaddingLeft],
        "inset" => &[P::Top, P::Right, P::Bottom, P::Left],
        "border" => &[
            P::BorderTopWidth,
            P::BorderRightWidth,
            P::BorderBottomWidth,
            P::BorderLeftWidth,
            P::BorderTopStyle,
            P::BorderRightStyle,
            P::BorderBottomStyle,
            P::BorderLeftStyle,
            P::BorderTopColor,
            P::BorderRightColor,
            P::BorderBottomColor,
            P::BorderLeftColor,
        ],
        "border-top" => &[P::BorderTopWidth, P::BorderTopStyle, P::BorderTopColor],
        "border-right" => &[P::BorderRightWidth, P::BorderRightStyle, P::BorderRightColor],
        "border-bottom" => &[P::BorderBottomWidth, P::BorderBottomStyle, P::BorderBottomColor],
        "border-left" => &[P::BorderLeftWidth, P::BorderLeftStyle, P::BorderLeftColor],
        "border-width" => {
            &[P::BorderTopWidth, P::BorderRightWidth, P::BorderBottomWidth, P::BorderLeftWidth]
        }
        "border-style" => {
            &[P::BorderTopStyle, P::BorderRightStyle, P::BorderBottomStyle, P::BorderLeftStyle]
        }
        "border-color" => {
            &[P::BorderTopColor, P::BorderRightColor, P::BorderBottomColor, P::BorderLeftColor]
        }
        "border-radius" => &[
            P::BorderTopLeftRadius,
            P::BorderTopRightRadius,
            P::BorderBottomRightRadius,
            P::BorderBottomLeftRadius,
        ],
        "background" => &[
            P::BackgroundColor,
            P::BackgroundImage,
            P::BackgroundPosition,
            P::BackgroundSize,
            P::BackgroundRepeat,
            P::BackgroundAttachment,
            P::BackgroundOrigin,
            P::BackgroundClip,
        ],
        "mask" => &[
            P::MaskImage, P::MaskPosition, P::MaskSize, P::MaskRepeat, P::MaskOrigin, P::MaskClip, P::MaskComposite, P::MaskMode,
        ],
        "outline" => &[P::OutlineWidth, P::OutlineStyle, P::OutlineColor],
        "border-inline" => &[
            P::BorderLeftWidth,
            P::BorderRightWidth,
            P::BorderLeftStyle,
            P::BorderRightStyle,
            P::BorderLeftColor,
            P::BorderRightColor,
        ],
        "border-block" => &[
            P::BorderTopWidth,
            P::BorderBottomWidth,
            P::BorderTopStyle,
            P::BorderBottomStyle,
            P::BorderTopColor,
            P::BorderBottomColor,
        ],
        "border-inline-width" => &[P::BorderLeftWidth, P::BorderRightWidth],
        "border-inline-style" => &[P::BorderLeftStyle, P::BorderRightStyle],
        "border-inline-color" => &[P::BorderLeftColor, P::BorderRightColor],
        "border-block-width" => &[P::BorderTopWidth, P::BorderBottomWidth],
        "border-block-style" => &[P::BorderTopStyle, P::BorderBottomStyle],
        "border-block-color" => &[P::BorderTopColor, P::BorderBottomColor],
        "all" => &ALL_LONGHANDS,
        "flex" => &[P::FlexGrow, P::FlexShrink, P::FlexBasis],
        "flex-flow" => &[P::FlexDirection, P::FlexWrap],
        "gap" => &[P::RowGap, P::ColumnGap],
        "font" => &[P::FontStyle, P::FontWeight, P::FontSize, P::LineHeight, P::FontFamily],
        "overflow" => &[P::OverflowX, P::OverflowY],
        "text-decoration" => {
            &[P::TextDecorationLine, P::TextDecorationStyle, P::TextDecorationColor, P::TextDecorationThickness]
        }
        "container" => &[P::ContainerName, P::ContainerType],
        "list-style" => &[P::ListStyleType],
        "place-content" => &[P::AlignContent, P::JustifyContent],
        "grid-column" => &[P::GridColumnStart, P::GridColumnEnd],
        "grid-row" => &[P::GridRowStart, P::GridRowEnd],
        "grid-area" => &[P::GridRowStart, P::GridColumnStart, P::GridRowEnd, P::GridColumnEnd],
        "grid-template" => &[P::GridTemplateRows, P::GridTemplateColumns, P::GridTemplateAreas],
        "grid" => &[
            P::GridTemplateRows,
            P::GridTemplateColumns,
            P::GridTemplateAreas,
            P::GridAutoFlow,
            P::GridAutoRows,
            P::GridAutoColumns,
        ],
        "border-spacing" => &[P::BorderSpacingH, P::BorderSpacingV],
        "place-items" => &[P::AlignItems, P::JustifyItems],
        "place-self" => &[P::AlignSelf, P::JustifySelf],
        "size" => &[P::Width, P::Height],
        "min-size" => &[P::MinWidth, P::MinHeight],
        "max-size" => &[P::MaxWidth, P::MaxHeight],
        "margin-inline" => &[P::MarginLeft, P::MarginRight],
        "margin-block" => &[P::MarginTop, P::MarginBottom],
        "padding-inline" => &[P::PaddingLeft, P::PaddingRight],
        "padding-block" => &[P::PaddingTop, P::PaddingBottom],
        "inset-inline" => &[P::Left, P::Right],
        "inset-block" => &[P::Top, P::Bottom],
        "white-space" => &[P::WhiteSpaceCollapse, P::TextWrapMode, P::WhiteSpaceTrim],
        "text-wrap" => &[P::TextWrapMode, P::TextWrapStyle],
        "contain-intrinsic-size" => &[P::ContainIntrinsicWidth, P::ContainIntrinsicHeight],
        "text-spacing" => &[P::TextSpacingTrim, P::TextAutospace],
        _ => return None,
    })
}

/// Maps aliases, logical properties (for left-to-right, top-to-bottom text)
/// and vendor-prefixed names to the property this engine implements.
pub(crate) fn canonical_property(name: &str) -> &str {
    let mapped = match name {
        "word-wrap" => "overflow-wrap",
        "grid-gap" => "gap",
        "grid-row-gap" => "row-gap",
        "grid-column-gap" => "column-gap",
        "inline-size" => "width",
        "block-size" => "height",
        "min-inline-size" => "min-width",
        "min-block-size" => "min-height",
        "max-inline-size" => "max-width",
        "max-block-size" => "max-height",
        "margin-inline-start" => "margin-left",
        "margin-inline-end" => "margin-right",
        "margin-block-start" => "margin-top",
        "margin-block-end" => "margin-bottom",
        "padding-inline-start" => "padding-left",
        "padding-inline-end" => "padding-right",
        "padding-block-start" => "padding-top",
        "padding-block-end" => "padding-bottom",
        "inset-inline-start" => "left",
        "inset-inline-end" => "right",
        "inset-block-start" => "top",
        "inset-block-end" => "bottom",
        "border-inline-start" => "border-left",
        "border-inline-end" => "border-right",
        "border-block-start" => "border-top",
        "border-block-end" => "border-bottom",
        "border-inline-start-width" => "border-left-width",
        "border-inline-end-width" => "border-right-width",
        "border-block-start-width" => "border-top-width",
        "border-block-end-width" => "border-bottom-width",
        "border-inline-start-style" => "border-left-style",
        "border-inline-end-style" => "border-right-style",
        "border-block-start-style" => "border-top-style",
        "border-block-end-style" => "border-bottom-style",
        "border-inline-start-color" => "border-left-color",
        "border-inline-end-color" => "border-right-color",
        "border-block-start-color" => "border-top-color",
        "border-block-end-color" => "border-bottom-color",
        "contain-intrinsic-inline-size" => "contain-intrinsic-width",
        "contain-intrinsic-block-size" => "contain-intrinsic-height",
        "overflow-inline" => "overflow-x",
        "overflow-block" => "overflow-y",
        "border-start-start-radius" => "border-top-left-radius",
        "border-start-end-radius" => "border-top-right-radius",
        "border-end-end-radius" => "border-bottom-right-radius",
        "border-end-start-radius" => "border-bottom-left-radius",
        other => other,
    };
    // A prefixed name that is a property of its own is no alias (`-webkit-line-clamp`).
    if PropId::from_name(mapped).is_some() {
        return mapped;
    }
    for prefix in ["-webkit-", "-moz-", "-ms-", "-o-"] {
        if let Some(rest) = mapped.strip_prefix(prefix) {
            if PropId::from_name(rest).is_some() || shorthand_longhands(rest).is_some() {
                return rest;
            }
        }
    }
    mapped
}

/// True when the cascade implements `name` (used by `@supports`).
pub fn is_supported_property(name: &str) -> bool {
    if name.starts_with("--") {
        return true;
    }
    let name = canonical_property(name);
    PropId::from_name(name).is_some() || shorthand_longhands(name).is_some()
}
