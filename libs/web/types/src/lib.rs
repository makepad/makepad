#![forbid(unsafe_code)]

pub mod coverage;
pub mod display_list;
pub mod geom;
pub mod input;
pub mod text;

pub use coverage::{ellipse_mask, polygon_mask, CoverageMask};
pub use display_list::{
    BlendMode, CanvasHandle, ClipShape, DecorationStyle, DisplayItem, DisplayList, FilterOp, FormControlKind, GradientFill,
    GradientKind, GradientStop, ImageHandle, PictureRef, ScrollId, SvgHandle, TextDecoration, MASK_LUMINANCE, MAX_FILTER_REACH_PX,
};
pub use geom::{BorderRadii, BorderStyle, Color, EdgeSizes, Point, Rect, Size};
pub use input::{CursorKind, PageCommand, PageEvent, WebInputEvent};
pub use text::{spacing_clusters, FixedTextMeasurer, FontMetrics, FontSpec, TextMeasurer};
