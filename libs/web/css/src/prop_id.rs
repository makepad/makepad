#![forbid(unsafe_code)]
//! Property ids: every longhand the cascade computes, the shorthands that
//! expand to them and the property-name aliases.

macro_rules! longhands {
    ($($variant:ident => $name:literal $(: $initial:literal => $parse:expr)?,)*) => {
        /// Every longhand property the cascade computes.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum PropId {
            $($variant,)*
        }

        impl PropId {
            /// The number of longhand ids.
            pub const COUNT: usize = [$(PropId::$variant,)*].len();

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

        // Only extended longhands with a local grammar supply the optional
        // initial value and parser. Spec family modules own their own grammars.
        macro_rules! extended_longhands {
            () => { &[$($(Def::new(PropId::$variant, $initial, $parse),)?)*] };
        }
        pub(crate) use extended_longhands;

        /// Every longhand but `direction` and `unicode-bidi`: what `all` sets
        /// (CSS Cascade 4 §3.2).
        const ALL_LONGHANDS: [PropId; [$(PropId::$variant,)*].len() - 2] = {
            let every = [$(PropId::$variant,)*];
            let mut out = [PropId::Color; [$(PropId::$variant,)*].len() - 2];
            let (mut i, mut j) = (0, 0);
            while i < every.len() {
                if !matches!(every[i], PropId::Direction | PropId::UnicodeBidi) {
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
    ColorInterpolation => "color-interpolation",
    ColorInterpolationFilters => "color-interpolation-filters",
    ImageRendering => "image-rendering",
    ScrollbarColor => "scrollbar-color": "auto" => scrollbar_color,
    TextTransform => "text-transform",
    TextIndent => "text-indent",
    OverflowWrap => "overflow-wrap",
    WordBreak => "word-break",
    Visibility => "visibility",
    Cursor => "cursor",
    PointerEvents => "pointer-events",
    ListStyleType => "list-style-type",
    Quotes => "quotes",
    BorderCollapse => "border-collapse",
    BorderSpacingH => "border-spacing-h",
    BorderSpacingV => "border-spacing-v",
    Hyphens => "hyphens",
    ColorScheme => "color-scheme",
    ForcedColorAdjust => "forced-color-adjust": "auto" => keywords!("auto", "none", "preserve-parent-color"),
    PrintColorAdjust => "print-color-adjust": "economy" => keywords!("economy", "exact"),
    LetterSpacing => "letter-spacing",
    WordSpacing => "word-spacing",
    TabSize => "tab-size",
    TextShadow => "text-shadow",
    AccentColor => "accent-color",
    CaretColor => "caret-color",
    TextEmphasisStyle => "text-emphasis-style",
    TextEmphasisColor => "text-emphasis-color",
    TextEmphasisPosition => "text-emphasis-position",
    TextUnderlinePosition => "text-underline-position",
    TextDecorationSkip => "text-decoration-skip",
    TextDecorationSkipInk => "text-decoration-skip-ink",
    TextDecorationSkipSpaces => "text-decoration-skip-spaces",
    CaretShape => "caret-shape": "auto" => keywords!("auto", "bar", "block", "underscore"),
    CaretAnimation => "caret-animation": "auto" => keywords!("auto", "manual"),
    WritingMode => "writing-mode": "horizontal-tb" => writing_mode,
    Interactivity => "interactivity": "auto" => keywords!("auto", "inert"),
    TextSizeAdjust => "text-size-adjust": "auto" => text_size_adjust,
    TextOrientation => "text-orientation": "mixed" => text_orientation,
    TextCombineUpright => "text-combine-upright": "none" => text_combine_upright,
    HangingPunctuation => "hanging-punctuation": "none" => hanging_punctuation,
    WordSpaceTransform => "word-space-transform": "none" => word_space_transform,
    HyphenateCharacter => "hyphenate-character": "auto" => hyphenate_character,
    HyphenateLimitChars => "hyphenate-limit-chars": "auto" => hyphenate_limit_chars,
    HyphenateLimitLines => "hyphenate-limit-lines": "no-limit" => hyphenate_limit_lines,
    LineBreak => "line-break": "auto" => keywords!("auto", "loose", "normal", "strict", "anywhere"),
    TextAlignLast => "text-align-last": "auto" => keywords!("auto", "start", "end", "left", "right", "center", "justify", "match-parent"),
    TextAlignAll => "text-align-all": "start" => keywords!("start", "end", "left", "right", "center", "justify", "match-parent"),
    TextSpacingTrim => "text-spacing-trim": "normal" => keywords!("normal", "auto", "space-all",
        "trim-both", "trim-all", "trim-start", "space-first"),
    TextAutospace => "text-autospace": "normal" => text_autospace,
    TextAutospaceSize => "text-autospace-size": "0.125" => number,
    RubyAlign => "ruby-align": "space-around" => keywords!("start", "center", "space-between", "space-around"),
    RubyMerge => "ruby-merge": "separate" => keywords!("separate", "merge", "auto"),
    RubyOverhang => "ruby-overhang": "auto" => ruby_overhang,
    RubyPosition => "ruby-position": "alternate" => ruby_position,
    MathDepth => "math-depth": "0" => math_depth,
    MathStyle => "math-style": "normal" => math_style,
    TextFit => "text-fit": "none" => text_fit,
    InterpolateSize => "interpolate-size": "numeric-only" => keywords!("numeric-only", "allow-keywords"),
    ImageOrientation => "image-orientation": "from-image" => keywords!("from-image", "none"),
    ImageResolution => "image-resolution": "1dppx" => image_resolution,
    CaptionSide => "caption-side": "top" => keywords!("top", "bottom"),
    EmptyCells => "empty-cells": "show" => keywords!("show", "hide"),
    BlockEllipsis => "block-ellipsis": "no-ellipsis" => |c, _| {
        let [one] = c else { return None };
        same(string_tok(one).or_else(|| one_of(c, &["no-ellipsis", "ellipsis"]))?)
    },
    FontFeatureSettings => "font-feature-settings": "normal" => font_feature_settings,
    FontWidth => "font-width",
    FontVariantLigatures => "font-variant-ligatures",
    FontVariantCaps => "font-variant-caps",
    FontVariantAlternates => "font-variant-alternates",
    FontVariantNumeric => "font-variant-numeric",
    FontVariantEastAsian => "font-variant-east-asian",
    FontVariantPosition => "font-variant-position",
    FontVariantEmoji => "font-variant-emoji",
    FontPresentation => "font-presentation": "auto" => keywords!("auto", "text", "emoji"),
    Speak => "speak": "auto" => keywords!("auto", "never", "always"),
    FontKerning => "font-kerning",
    FontOpticalSizing => "font-optical-sizing",
    FontSizeAdjust => "font-size-adjust",
    FontVariationSettings => "font-variation-settings",
    FontPalette => "font-palette",
    FontLanguageOverride => "font-language-override",
    FontSynthesisWeight => "font-synthesis-weight",
    FontSynthesisStyle => "font-synthesis-style",
    FontSynthesisSmallCaps => "font-synthesis-small-caps",
    FontSynthesisPosition => "font-synthesis-position",
    ListStyleImage => "list-style-image": "none" => list_style_image,
    ListStylePosition => "list-style-position": "outside" => keywords!("inside", "outside"),
    TextRendering => "text-rendering": "auto" => keywords!("auto", "optimizespeed", "optimizelegibility", "geometricprecision"),
    WebkitTextStrokeWidth => "-webkit-text-stroke-width": "0px" => crate::multicol_props::column_rule_width,
    WebkitTextStrokeColor => "-webkit-text-stroke-color": "currentcolor" => color_or_current,
    WebkitTextFillColor => "-webkit-text-fill-color": "currentcolor" => color_or_current,
    Orphans => "orphans": "2" => crate::multicol_props::orphans_widows,
    Widows => "widows": "2" => crate::multicol_props::orphans_widows,
    TextBoxEdge => "text-box-edge": "auto" => text_box_edge,
    Fill => "fill",
    Stroke => "stroke",
    DynamicRangeLimit => "dynamic-range-limit": "no-limit" => dynamic_range_limit,
    FillColor => "fill-color",
    StrokeColor => "stroke-color",
    TextUnderlineOffset => "text-underline-offset",
    FillRule => "fill-rule",
    FillOpacity => "fill-opacity",
    StrokeOpacity => "stroke-opacity",
    StrokeWidth => "stroke-width",
    StrokeDashoffset => "stroke-dashoffset",
    StrokeDasharray => "stroke-dasharray",
    StrokeLinecap => "stroke-linecap",
    StrokeLinejoin => "stroke-linejoin",
    StrokeMiterlimit => "stroke-miterlimit",
    PaintOrder => "paint-order",
    MarkerStart => "marker-start",
    MarkerMid => "marker-mid",
    MarkerEnd => "marker-end",
    TextAnchor => "text-anchor",
    ShapeRendering => "shape-rendering",
    DominantBaseline => "dominant-baseline",
    InitialLetterAlign => "initial-letter-align": "alphabetic" => initial_letter_align,
    InitialLetterWrap => "initial-letter-wrap": "none" => initial_letter_wrap,
    Direction => "direction",
    D => "d",
    Display => "display",
    Position => "position",
    Float => "float",
    Clear => "clear",
    Zoom => "zoom": "1" => zoom,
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
    BoxShadowOffset => "box-shadow-offset",
    BoxShadowColor => "box-shadow-color",
    BoxShadowBlur => "box-shadow-blur",
    BoxShadowSpread => "box-shadow-spread",
    BoxShadowPosition => "box-shadow-position",
    BorderClip => "border-clip",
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
    TextDecorationFill => "text-decoration-fill",
    TextDecorationStroke => "text-decoration-stroke",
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
    Page => "page": "auto" => page,
    BookmarkLevel => "bookmark-level": "none" => |c, ctx| integer_or(c, ctx, "none", 1),
    BookmarkState => "bookmark-state": "open" => keywords!("open", "closed"),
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
    AnimationRangeStart => "animation-range-start": "normal" => |c, ctx| crate::anim::range::boundary(c, ctx, "0%"),
    AnimationRangeEnd => "animation-range-end": "normal" => |c, ctx| crate::anim::range::boundary(c, ctx, "100%"),
    AnimationTimeline => "animation-timeline": "auto" => crate::anim::range::timeline,
    AspectRatio => "aspect-ratio",
    BackgroundClip => "background-clip",
    GridTemplateAreas => "grid-template-areas",
    ObjectFit => "object-fit",
    ObjectPosition => "object-position",
    BackgroundSize => "background-size",
    BackgroundPositionX => "background-position-x",
    BackgroundPositionY => "background-position-y",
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
    Appearance => "appearance": "none" => keywords!("none", "auto", "base", "base-select",
        "menulist-button", "textfield", "searchfield",
        "textarea", "checkbox", "radio", "menulist", "listbox", "meter", "progress-bar", "button"),
    FieldSizing => "field-sizing": "fixed" => keywords!("fixed", "content"),
    Resize => "resize": "none" => keywords!("none", "both", "horizontal", "vertical", "block", "inline"),
    NavUp => "nav-up": "auto" => navigation,
    NavRight => "nav-right": "auto" => navigation,
    NavDown => "nav-down": "auto" => navigation,
    NavLeft => "nav-left": "auto" => navigation,
    BackgroundAttachment => "background-attachment",
    WhiteSpaceTrim => "white-space-trim",
    ReadingFlow => "reading-flow",
    TransformStyle => "transform-style": "flat" => keywords!("flat", "preserve-3d"),
    Contain => "contain": "none" => contain,
    ContentVisibility => "content-visibility": "visible" => keywords!("visible", "auto", "hidden"),
    PerspectiveOrigin => "perspective-origin",
    TransformBox => "transform-box",
    MaskType => "mask-type",
    FloodColor => "flood-color",
    LightingColor => "lighting-color",
    MarginTrim => "margin-trim": "none" => crate::sizing_ext::margin_trim,
    ContainIntrinsicWidth => "contain-intrinsic-width": "none" => crate::sizing_ext::contain_intrinsic_axis,
    ContainIntrinsicHeight => "contain-intrinsic-height": "none" => crate::sizing_ext::contain_intrinsic_axis,
    OverflowClipMargin => "overflow-clip-margin": "0px" => crate::sizing_ext::overflow_clip_margin,
    ObjectViewBox => "object-view-box": "none" => crate::sizing_ext::object_view_box,
    ScrollbarGutter => "scrollbar-gutter": "auto" => crate::sizing_ext::scrollbar_gutter,
    Perspective => "perspective": "none" => perspective,
    ScrollAxisLock => "scroll-axis-lock": "auto" => AUTO_NONE,
    ScrollBehavior => "scroll-behavior": "auto" => keywords!("auto", "smooth"),
    ScrollInitialTarget => "scroll-initial-target": "none" => keywords!("none", "nearest"),
    OverflowAnchor => "overflow-anchor": "auto" => AUTO_NONE,
    ScrollSnapAlign => "scroll-snap-align": "none" => snap_align,
    ScrollTargetGroup => "scroll-target-group": "none" => keywords!("none", "auto"),
    ScrollMarkerGroup => "scroll-marker-group": "none" => crate::carousel_props::scroll_marker_group,
    Overlay => "overlay": "none" => overlay,
    ReadingOrder => "reading-order": "0" => reading_order,
    WrapInside => "wrap-inside": "auto" => keywords!("auto", "avoid"),
    TextGroupAlign => "text-group-align": "none" => keywords!("none", "start", "end", "left", "right", "center"),
    GridLanesDirection => "grid-lanes-direction": "normal" => grid_lanes_direction,
    GridLanesPack => "grid-lanes-pack": "normal" => keywords!("normal", "dense"),
    BorderImageSource => "border-image-source": "none" => image_or_none,
    BorderImageOutset => "border-image-outset": "0" => crate::mask_border::outset,
    BorderImageRepeat => "border-image-repeat": "stretch" => crate::mask_border::repeat,
    BorderImageSlice => "border-image-slice": "100%" => crate::mask_border::slice,
    BorderImageWidth => "border-image-width": "1" => crate::mask_border::width,
    ShapeOutside => "shape-outside",
    FitTolerance => "fit-tolerance": "normal" => fit_tolerance,
    ViewTransitionName => "view-transition-name": "none" => view_transition_name,
    ViewTransitionGroup => "view-transition-group": "normal" => |c, _| {
        let [one] = c else { return None };
        same(one_of(c, &["normal", "nearest", "contain"]).or_else(|| custom_ident(one, &[]))?)
    },
    ViewTransitionClass => "view-transition-class": "none" => view_transition_class,
    ScrollbarWidth => "scrollbar-width": "auto" => keywords!("auto", "thin", "none"),
    ImageAnimation => "image-animation": "normal" => keywords!("normal", "running", "paused", "stopped"),
    WrapFlow => "wrap-flow": "auto" => keywords!("auto", "both", "start", "end", "minimum", "maximum", "clear"),
    WrapThrough => "wrap-through": "wrap" => keywords!("wrap", "none"),
    Continue => "continue": "normal" => keywords!("normal", "discard", "collapse", "-webkit-legacy"),
    FlexLineCount => "flex-line-count": "1" => |c, ctx| integer_or(c, ctx, "", 1),
    FrameSizing => "frame-sizing": "auto" => keywords!("auto", "content-width", "content-height",
        "content-block-size", "content-inline-size"),
    MaxLines => "max-lines": "auto" => crate::overflow_props::max_lines,
    MaskBorderSource => "mask-border-source": "none" => crate::mask_border::source,
    MaskBorderSlice => "mask-border-slice": "0" => crate::mask_border::slice,
    MaskBorderWidth => "mask-border-width": "auto" => crate::mask_border::width,
    MaskBorderOutset => "mask-border-outset": "0" => crate::mask_border::outset,
    MaskBorderRepeat => "mask-border-repeat": "stretch" => crate::mask_border::repeat,
    MaskBorderMode => "mask-border-mode": "alpha" => crate::mask_border::mode,
    UnicodeBidi => "unicode-bidi": "normal" => keywords!("normal", "embed", "isolate",
        "bidi-override", "isolate-override", "plaintext"),
    BackgroundBlendMode => "background-blend-mode": "normal" => background_blend_mode,
    ColumnCount => "column-count": "auto" => crate::multicol_props::column_count,
    ColumnWidth => "column-width": "auto" => crate::multicol_props::column_width,
    ColumnSpan => "column-span": "none" => keywords!("none", "all", "auto"),
    ColumnFill => "column-fill": "balance" => keywords!("auto", "balance", "balance-all"),
    ColumnRuleWidth => "column-rule-width",
    ColumnRuleStyle => "column-rule-style",
    ColumnRuleColor => "column-rule-color",
    BreakBefore => "break-before": "auto" => crate::multicol_props::break_between,
    BreakAfter => "break-after": "auto" => crate::multicol_props::break_between,
    BreakInside => "break-inside": "auto" => crate::multicol_props::break_inside,
    AnchorName => "anchor-name",
    AnchorScope => "anchor-scope",
    PositionAnchor => "position-anchor",
    PositionArea => "position-area",
    PositionTryOrder => "position-try-order",
    PositionTryFallbacks => "position-try-fallbacks",
    PositionVisibility => "position-visibility",
    ShapeMargin => "shape-margin",
    ShapeImageThreshold => "shape-image-threshold",
    RowRuleWidth => "row-rule-width",
    RowRuleStyle => "row-rule-style",
    RowRuleColor => "row-rule-color",
    ColumnRuleBreak => "column-rule-break",
    RowRuleBreak => "row-rule-break",
    ColumnRuleVisibilityItems => "column-rule-visibility-items",
    RowRuleVisibilityItems => "row-rule-visibility-items",
    RuleOverlap => "rule-overlap",
    ColumnRuleInsetCapStart => "column-rule-inset-cap-start",
    ColumnRuleInsetCapEnd => "column-rule-inset-cap-end",
    ColumnRuleInsetJunctionStart => "column-rule-inset-junction-start",
    ColumnRuleInsetJunctionEnd => "column-rule-inset-junction-end",
    RowRuleInsetCapStart => "row-rule-inset-cap-start",
    RowRuleInsetCapEnd => "row-rule-inset-cap-end",
    RowRuleInsetJunctionStart => "row-rule-inset-junction-start",
    RowRuleInsetJunctionEnd => "row-rule-inset-junction-end",
    CornerTopLeftShape => "corner-top-left-shape",
    CornerTopRightShape => "corner-top-right-shape",
    CornerBottomRightShape => "corner-bottom-right-shape",
    CornerBottomLeftShape => "corner-bottom-left-shape",
    OffsetPosition => "offset-position",
    OffsetPath => "offset-path",
    OffsetDistance => "offset-distance",
    OffsetRotate => "offset-rotate",
    OffsetAnchor => "offset-anchor",
    ColumnHeight => "column-height": "auto" => crate::multicol_props::column_width,
    ColumnWrap => "column-wrap": "auto" => keywords!("auto", "nowrap", "wrap"),
    BoxDecorationBreak => "box-decoration-break": "slice" => keywords!("slice", "clone"),
    BorderShape => "border-shape",
    ScrollMarginTop => "scroll-margin-top": "0px" => scroll_margin,
    ScrollMarginRight => "scroll-margin-right": "0px" => scroll_margin,
    ScrollMarginBottom => "scroll-margin-bottom": "0px" => scroll_margin,
    ScrollMarginLeft => "scroll-margin-left": "0px" => scroll_margin,
    ScrollPaddingTop => "scroll-padding-top": "auto" => scroll_padding,
    ScrollPaddingRight => "scroll-padding-right": "auto" => scroll_padding,
    ScrollPaddingBottom => "scroll-padding-bottom": "auto" => scroll_padding,
    ScrollPaddingLeft => "scroll-padding-left": "auto" => scroll_padding,
    ScrollSnapType => "scroll-snap-type": "none" => snap_type,
    ScrollSnapStop => "scroll-snap-stop": "normal" => keywords!("normal", "always", "before"),
    TextBoxTrim => "text-box-trim": "none" => keywords!("none", "trim-start", "trim-end", "trim-both"),
    OverscrollBehaviorX => "overscroll-behavior-x": "auto" => OVERSCROLL,
    OverscrollBehaviorY => "overscroll-behavior-y": "auto" => OVERSCROLL,
    BlockStepSize => "block-step-size": "none" => block_step_size,
    BlockStepInsert => "block-step-insert": "margin-box" => keywords!("margin-box", "padding-box", "content-box"),
    BlockStepAlign => "block-step-align": "auto" => keywords!("auto", "center", "start", "end"),
    BlockStepRound => "block-step-round": "up" => keywords!("up", "down", "nearest"),
    X => "x",
    Y => "y",
    Cx => "cx",
    Cy => "cy",
    R => "r",
    Rx => "rx",
    Ry => "ry",
    FloodOpacity => "flood-opacity",
    StopOpacity => "stop-opacity",
    StopColor => "stop-color",
    VectorEffect => "vector-effect",
    AlignmentBaseline => "alignment-baseline",
    BaselineSource => "baseline-source",
    BaselineShift => "baseline-shift",
    InitialLetter => "initial-letter": "normal" => initial_letter,
    TextDecorationInset => "text-decoration-inset",
    TouchAction => "touch-action": "auto" => touch_action,
    UserSelect => "user-select": "auto" => keywords!("auto", "text", "none", "contain", "all"),
    LinkParameters => "link-parameters": "none" => crate::url_mod::link_parameters,
}

/// The longhands a `getComputedStyle()` declaration enumerates, sorted by
/// name (CSSOM §6.7: the indexed properties of a resolved declaration).
pub fn computed_longhand_names() -> &'static [&'static str] {
    static NAMES: std::sync::OnceLock<Vec<&'static str>> = std::sync::OnceLock::new();
    NAMES.get_or_init(|| {
        let mut names: Vec<&'static str> = ALL_LONGHANDS.iter().chain([PropId::Direction, PropId::UnicodeBidi].iter())
            .map(|p| p.name())
            .filter(|n| !matches!(*n, "border-spacing-h" | "border-spacing-v"))
            .collect();
        names.sort_unstable();
        names
    })
}

impl PropId {
    /// An exact longhand spelling that uses its tokens unchanged. Aliases need
    /// normalization first and the legacy line clamp also sets other longhands.
    pub(crate) fn direct(name: &str) -> Option<Self> {
        Self::from_name(name).filter(|id| *id != Self::WebkitLineClamp)
    }

    pub fn is_inherited(self) -> bool {
        (self as usize) <= (PropId::Direction as usize)
    }
}

// A bracketed edge group uses this shorthand's physical longhands for logical resolution too.
macro_rules! shorthand_table {
    ($($name:literal $([$edge:ident])? => $longhands:expr,)*
        gaps { $($gap:literal => $ids:expr,)* }
        sides [ $($side:literal),+ ]
        corners [ $($corner:literal),+ ]
    ) => {
        impl crate::logical::EdgeGroup {
            pub(crate) fn sides(self) -> &'static [PropId; 4] {
                match self {
                    $($(Self::$edge => $longhands,)?)*
                }
            }
        }

        /// Every shorthand name the cascade expands.
        pub(crate) const SHORTHAND_NAMES: &[&str] = &[
            $($name,)* $($gap,)*
            "corner", $(concat!("corner-", $side),)+ $(concat!("corner-", $corner),)+
            $(concat!("border-", $side, "-radius"),)+
            "corner-shape", $(concat!("corner-", $side, "-shape"),)+
        ];

        /// Gaps also need a family-specific lookup when expanding or serializing.
        pub(crate) fn gap_longhands(name: &str) -> Option<&'static [PropId]> {
            Some(match name {
                $($gap => $ids,)*
                _ => return None,
            })
        }

        /// The longhands a shorthand sets, or `None` for other properties.
        pub(crate) fn shorthand_longhands(name: &str) -> Option<&'static [PropId]> {
            Some(match name {
                $($name => $longhands,)*
                $($gap => $ids,)*
                "corner" | "corner-shape"
                $(| concat!("corner-", $side) | concat!("border-", $side, "-radius") | concat!("corner-", $side, "-shape"))+
                $(| concat!("corner-", $corner))+ => crate::corner_props::longhands(name)?,
                _ => return None,
            })
        }
    };
}

use crate::gaps_props::{COLUMN_INSET, COLUMN_RULE, ROW_INSET, ROW_RULE, RULE, RULE_INSET};
use PropId as P;
shorthand_table! {
        "-webkit-line-clamp" => &[P::WebkitLineClamp, P::Continue, P::BlockEllipsis, P::MaxLines],
        "transition" => &crate::anim::TRANSITION,
        "animation" => &crate::anim::ANIMATION,
        "animation-range" => &[P::AnimationRangeStart, P::AnimationRangeEnd],
        "margin" [Margin] => &[P::MarginTop, P::MarginRight, P::MarginBottom, P::MarginLeft],
        "padding" [Padding] => &[P::PaddingTop, P::PaddingRight, P::PaddingBottom, P::PaddingLeft],
        "inset" [Inset] => &[P::Top, P::Right, P::Bottom, P::Left],
        "scroll-margin" [ScrollMargin] => &[P::ScrollMarginTop, P::ScrollMarginRight, P::ScrollMarginBottom, P::ScrollMarginLeft],
        "scroll-padding" [ScrollPadding] => {
            &[P::ScrollPaddingTop, P::ScrollPaddingRight, P::ScrollPaddingBottom, P::ScrollPaddingLeft]
        },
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
            // Reset-only subproperties of border (CSS Backgrounds §4.4).
            P::BorderImageSource,
            P::BorderImageSlice,
            P::BorderImageWidth,
            P::BorderImageOutset,
            P::BorderImageRepeat,
        ],
        "border-top" => &[P::BorderTopWidth, P::BorderTopStyle, P::BorderTopColor],
        "border-right" => &[P::BorderRightWidth, P::BorderRightStyle, P::BorderRightColor],
        "border-bottom" => &[P::BorderBottomWidth, P::BorderBottomStyle, P::BorderBottomColor],
        "border-left" => &[P::BorderLeftWidth, P::BorderLeftStyle, P::BorderLeftColor],
        "border-width" [BorderWidth] => &[P::BorderTopWidth, P::BorderRightWidth, P::BorderBottomWidth, P::BorderLeftWidth],
        "border-style" [BorderStyle] => &[P::BorderTopStyle, P::BorderRightStyle, P::BorderBottomStyle, P::BorderLeftStyle],
        "border-color" [BorderColor] => &[P::BorderTopColor, P::BorderRightColor, P::BorderBottomColor, P::BorderLeftColor],
        "border-radius" => &crate::corner_props::RADIUS_IDS,
        "background" => &[
            P::BackgroundColor,
            P::BackgroundImage,
            P::BackgroundPositionX,
            P::BackgroundPositionY,
            P::BackgroundSize,
            P::BackgroundRepeat,
            P::BackgroundAttachment,
            P::BackgroundOrigin,
            P::BackgroundClip,
        ],
        "mask" => &[
            P::MaskImage, P::MaskPosition, P::MaskSize, P::MaskRepeat, P::MaskOrigin, P::MaskClip, P::MaskComposite, P::MaskMode,
            P::MaskBorderSource, P::MaskBorderSlice, P::MaskBorderWidth, P::MaskBorderOutset, P::MaskBorderRepeat, P::MaskBorderMode,
        ],
        "mask-border" => &crate::mask_border::LONGHANDS,
        "border-image" => &crate::mask_border::BORDER_LONGHANDS,
        "offset" => &crate::motion_props::OFFSET,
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
        "font" => &crate::fonts_props::FONT,
        "font-variant" => &crate::fonts_props::VARIANT,
        "font-synthesis" => &crate::fonts_props::SYNTHESIS,
        "overflow" => &[P::OverflowX, P::OverflowY],
        "background-position" => &[P::BackgroundPositionX, P::BackgroundPositionY],
        "text-emphasis" => &[P::TextEmphasisStyle, P::TextEmphasisColor],
        "text-decoration" => {
            &[P::TextDecorationLine, P::TextDecorationStyle, P::TextDecorationColor, P::TextDecorationThickness]
        },
        "container" => &[P::ContainerName, P::ContainerType],
        "list-style" => &[P::ListStyleType, P::ListStylePosition, P::ListStyleImage],
        "columns" => &[P::ColumnWidth, P::ColumnCount, P::ColumnHeight, P::ColumnWrap],
        "page-break-before" => &[P::BreakBefore],
        "page-break-after" => &[P::BreakAfter],
        "page-break-inside" => &[P::BreakInside],
        "grid-lanes" => &[P::GridTemplateColumns, P::GridTemplateRows, P::GridTemplateAreas, P::GridLanesDirection],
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
        "scroll-margin-inline" => &[P::ScrollMarginLeft, P::ScrollMarginRight],
        "scroll-margin-block" => &[P::ScrollMarginTop, P::ScrollMarginBottom],
        "scroll-padding-inline" => &[P::ScrollPaddingLeft, P::ScrollPaddingRight],
        "scroll-padding-block" => &[P::ScrollPaddingTop, P::ScrollPaddingBottom],
        "white-space" => &[P::WhiteSpaceCollapse, P::TextWrapMode, P::WhiteSpaceTrim],
        "text-wrap" => &[P::TextWrapMode, P::TextWrapStyle],
        "contain-intrinsic-size" => &[P::ContainIntrinsicWidth, P::ContainIntrinsicHeight],
        "text-spacing" => &[P::TextSpacingTrim, P::TextAutospace],
        "text-box" => &[P::TextBoxTrim, P::TextBoxEdge],
        "-webkit-text-stroke" => &[P::WebkitTextStrokeWidth, P::WebkitTextStrokeColor],
        "marker" => &crate::svg_props::MARKERS,
        "vertical-align" => &crate::svg_props::VERTICAL,
        "overscroll-behavior" => &[P::OverscrollBehaviorX, P::OverscrollBehaviorY],
        "block-step" => &[P::BlockStepSize, P::BlockStepInsert, P::BlockStepAlign, P::BlockStepRound],
        "position-try" => &[P::PositionTryOrder, P::PositionTryFallbacks],
    gaps {
        "column-rule" => &COLUMN_RULE,
        "row-rule" => &ROW_RULE,
        "rule" => &RULE,
        "rule-width" => &[P::ColumnRuleWidth, P::RowRuleWidth],
        "rule-style" => &[P::ColumnRuleStyle, P::RowRuleStyle],
        "rule-color" => &[P::ColumnRuleColor, P::RowRuleColor],
        "rule-break" => &[P::ColumnRuleBreak, P::RowRuleBreak],
        "rule-visibility-items" => &[P::ColumnRuleVisibilityItems, P::RowRuleVisibilityItems],
        "column-rule-inset" => &COLUMN_INSET,
        "row-rule-inset" => &ROW_INSET,
        "rule-inset" => &RULE_INSET,
        "column-rule-inset-cap" => &COLUMN_INSET[..2],
        "row-rule-inset-cap" => &ROW_INSET[..2],
        "column-rule-inset-junction" => &COLUMN_INSET[2..],
        "row-rule-inset-junction" => &ROW_INSET[2..],
        "rule-inset-cap" => &[P::ColumnRuleInsetCapStart, P::ColumnRuleInsetCapEnd, P::RowRuleInsetCapStart, P::RowRuleInsetCapEnd],
        "rule-inset-junction" => &[
            P::ColumnRuleInsetJunctionStart, P::ColumnRuleInsetJunctionEnd, P::RowRuleInsetJunctionStart, P::RowRuleInsetJunctionEnd,
        ],
        "column-rule-inset-start" => &[P::ColumnRuleInsetCapStart, P::ColumnRuleInsetJunctionStart],
        "column-rule-inset-end" => &[P::ColumnRuleInsetCapEnd, P::ColumnRuleInsetJunctionEnd],
        "row-rule-inset-start" => &[P::RowRuleInsetCapStart, P::RowRuleInsetJunctionStart],
        "row-rule-inset-end" => &[P::RowRuleInsetCapEnd, P::RowRuleInsetJunctionEnd],
        "rule-inset-start" => &[
            P::ColumnRuleInsetCapStart, P::ColumnRuleInsetJunctionStart,
            P::RowRuleInsetCapStart, P::RowRuleInsetJunctionStart,
        ],
        "rule-inset-end" => &[P::ColumnRuleInsetCapEnd, P::ColumnRuleInsetJunctionEnd, P::RowRuleInsetCapEnd, P::RowRuleInsetJunctionEnd],
    }
    sides ["top", "right", "bottom", "left", "block-start", "block-end", "inline-start", "inline-end"]
    corners ["top-left", "top-right", "bottom-right", "bottom-left", "start-start", "start-end", "end-start", "end-end"]
}

/// Maps aliases, logical properties (for left-to-right, top-to-bottom text)
/// and vendor-prefixed names to the property this engine implements.
pub(crate) fn canonical_property(name: &str) -> &str {
    crate::logical::physical_name(name, Default::default()).unwrap_or_else(|| aliased_property(name))
}

/// Strip a single vendor prefix. The caller still checks which aliases it accepts.
pub(crate) fn unprefixed(name: &str) -> &str {
    if !name.starts_with('-') { return name; }
    ["-webkit-", "-moz-", "-ms-", "-o-"].iter().find_map(|&p| name.strip_prefix(p)).unwrap_or(name)
}

pub(crate) fn aliased_property(name: &str) -> &str {
    let mapped = match name {
        "word-wrap" => "overflow-wrap",
        "initial-letters" => "initial-letter",
        "initial-letters-align" => "initial-letter-align",
        "initial-letters-wrap" => "initial-letter-wrap",
        "color-adjust" => "print-color-adjust",
        "-webkit-box-decoration-break" => "box-decoration-break",
        "font-stretch" => "font-width",
        "grid-gap" => "gap",
        "grid-row-gap" => "row-gap",
        "grid-column-gap" => "column-gap",
        other => other,
    };
    // A prefixed name that is a property of its own is no alias (`-webkit-line-clamp`).
    if !mapped.starts_with('-') || PropId::from_name(mapped).is_some() {
        return mapped;
    }
    let rest = unprefixed(mapped);
    if PropId::from_name(rest).is_some() || shorthand_longhands(rest).is_some() { rest } else { mapped }
}

/// True when the cascade implements `name` (used by `@supports`).
pub fn is_supported_property(name: &str) -> bool {
    if name.starts_with("--") {
        return true;
    }
    let name = canonical_property(name);
    PropId::from_name(name).is_some() || shorthand_longhands(name).is_some()
}

#[cfg(test)]
#[test]
fn shorthand_names_and_expansions_agree() {
    for name in SHORTHAND_NAMES {
        assert!(shorthand_longhands(name).is_some_and(|ids| !ids.is_empty()), "{name}");
    }
    for name in ["corner-topshape", "corner-top--shape", "corner-start-radius", "rule-inset-middle"] {
        assert!(shorthand_longhands(name).is_none(), "{name}");
    }
}
