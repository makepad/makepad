#![forbid(unsafe_code)]
//! The MakepadOS Web Browser on Makepad's GPU stack: what turns a page session's `DisplayList`
//! into draw calls, and what carries commands and events between the chrome and that session.
//!
//! * [`domain_ipc`] frames `PageCommand` and `PageEvent` (a whole `DisplayList` included) as
//!   bytes, for a session on another thread or in another MakepadOS Relax Domain.
//! * [`image_store`] holds the pictures a list names by handle ([`WebResourceStore`]).
//! * [`draw_web_box`] is the one shader for CSS boxes ([`DrawWebBox`]).
//! * [`text_measurer`] maps CSS fonts onto Makepad's text stack ([`WebFonts`]) and measures
//!   with it ([`MakepadTextMeasurer`]).
//! * [`painter`] plans and submits a list's draws ([`DisplayListPainter`]).
//! * [`web_surface`] is the widget: it shows a list and reports input ([`WebSurface`]).
//! * [`compositor`] scrolls a tab's committed list by itself while its page is busy
//!   ([`CompositorState`]).
//!
//! A placement that commits scenes is composited from these instead:
//!
//! * [`scene_cull`] installs a site's scene commits and derives what a frame draws and hits
//!   ([`SceneCuller`]).
//! * [`scroll_state`] holds the scroll offsets the compositor moves and places wheels
//!   ([`ScrollState`]); [`SceneCompositor`] ties both to the scene's animations.
//! * [`effect_cache`] keeps effect targets by everything their pixels follow ([`EffectCache`]).
//! * [`surface_table`] resolves the host surfaces a scene names and retires their frames by
//!   the GPU's word ([`SurfaceTable`], [`VideoTextureRing`]).

pub use makepad_widgets;
pub use makepad_web_types as wt;

pub use wt::domain_ipc;
pub mod draw_web_box;
pub mod draw_web_nv12;
mod draw_web_blend;
mod draw_web_calls;
mod draw_web_fx;
mod draw_order;
pub mod font_catalog;
pub mod image_store;
mod form_controls;
mod layers;
mod paint_plan;
pub mod painter;
pub mod perf_stats;
pub mod spatial_plan;
pub mod svg_tier;
mod affine;
mod embedded_surface;
mod surface_hit;
mod svg_reference;
pub use surface_hit::SurfaceHit;
pub mod compositor;
pub mod effect_cache;
pub mod scene_cull;
pub mod scroll_state;
pub mod surface_table;
pub mod text_measurer;
pub mod web_surface;

pub use compositor::{
    CompositorFrame, CompositorLayers, CompositorScrollResult, CompositorState, FrameInstallAction, LayerProperty,
    LayerSlot, LayoutNodeId, NestedScrollRect, PageFrameClock, ScrollLayer,
    PageFrameStats, SceneCompositor, SceneView, ScrollFallbackReason, ScrollShiftPlan, shift_display_list_root_scroll, PAGE_HITCH_MS,
};
pub use effect_cache::{block_backing, DepHasher, EffectCache, EffectCacheStats, EffectKey};
pub use scene_cull::{CommitAcks, CommitRefusal, CullStats, CulledScene, Installed, SceneCuller};
pub use scroll_state::{ScrollState, ScrollStats, SiteWheel, WheelPlan, WheelToSite};
pub use surface_table::{
    FrameSerials, InFlight, Leased, PlacementAuth, PublishRefused, RetirementStats, SurfacePicture, SurfaceRetirement,
    SurfaceTable, SurfaceTableStats, VideoTextureRing, FRAMES_BEHIND,
};
pub use domain_ipc::IpcError;
pub use draw_web_box::DrawWebBox;
pub use draw_web_nv12::DrawWebNv12;
pub use font_catalog::{FontCatalog, FontFaceBytes, FontLookupRequest, SiteTextMeasurer};
/// The catalog a scene's text names its faces in ([`FontCatalog::shaper`]).
pub use makepad_web_paint::ShaperCatalog;
pub use image_store::{ImageMemoryStats, WebResourceStore, WebSvg, WebVideoFrame, WebVideoTextures, IMAGE_LIMITS};
pub use layers::LayerMemoryStats;
pub use painter::{plan_paint, plan_paint_with, BackdropPlan, DisplayListPainter, LayerKind, LayerPlan, PaintOp, PaintPlan, PaintStats, PlanEnv, SurfaceRefreshStats};
pub use paint_plan::{LayerSpec, PaintPlanScratch, PlanOp, PlanEnv as LayerBudget};
pub use perf_stats::{CacheHitCounter, RenderProfileSnapshot};
pub use spatial_plan::{can_reuse_for_scroll_update, plan_paint_indexed, plan_windowed, plan_windowed_into, DisplayListSpatialIndex};
pub use svg_tier::{classify_svg_tier, rasterize_svg_rgba, SvgRenderTier};
pub use text_measurer::{MakepadTextMeasurer, WebFonts};
pub use web_surface::{SurfaceScrollPhase, VideoPresentation, WebSurface, WebSurfaceAction, WebSurfaceRef, WebSurfaceWidgetRefExt};

/// Register shaders (`DrawWebBox`) and widgets (`WebSurface`) with the Makepad Splash VM, after
/// `makepad_widgets::script_mod`.
pub fn script_mod(vm: &mut makepad_widgets::ScriptVm) {
    draw_web_box::device_override::script_mod(vm);
    draw_web_box::script_mod(vm);
    draw_web_nv12::script_mod(vm);
    draw_web_blend::script_mod(vm);
    layers::script_mod(vm);
    draw_web_fx::script_mod(vm);
    text_measurer::script_mod(vm);
    web_surface::script_mod(vm);
}
