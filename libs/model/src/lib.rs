//! Editable model documents. All evaluation and serialization belongs on a worker.
//!
//! The authoritative state is a checkpoint and a typed transaction log. Render
//! meshes are derived products. No UI, network, locks or thread creation live here.

mod baked;
pub use baked::{BakedMesh, MaterialRun, ObjectGeometry};
mod canon;
mod atlas;
mod document;
mod export;
mod ops;
mod texture;
mod service;
mod rig;
mod soft_body;
mod soft_review;
pub use soft_body::{SoftBodyBind, SoftBodyAttachmentRequest, SoftBodySettings, SoftBodyMetadata, SoftBodyBinding, SoftBodyAttachment};
mod primitives;
pub mod transform;
pub use transform::Transform;

pub use document::*;
pub use export::*;
pub use ops::*;
pub use texture::*;
pub use service::{inspect_document, EXTENDED_INSPECTION_DOMAINS, MAX_REPLY_BYTES};
pub use rig::*;
pub use makepad_strict_json as json;

/// Version of what the model engine builds from a given program. Hosts that
/// cache built products by program hash mix it into the key, so a change to
/// generated geometry rebuilds them once. 2: portable transcendentals (the
/// same bits on every platform, so a product built on one machine is the
/// one every other machine would build). 3: model-wide automatic LODs with
/// world-space screen error, per-part overrides, mesh reuse and empty levels.
/// 4: script-authored rounded boxes choose their recorded segments from the
/// radius and chord-error target. 5: LOD levels keep the part's own vertices,
/// bounded by sampled world-space surface deviation. 6: automatic LODs add a
/// third level at 100 radii, and an authored empty level alone hides a part
/// from its distance while keeping nearer automatic levels.
/// 7: LOD bounds are certified (every point, both directions), not sampled.
/// 8: a document holds canonical zeros (-0.0 is +0.0), so a product built in
/// memory is the one its reopened source builds.
/// 9: a far stand-in carries its depth atlas (render impostor.rs) in its
/// material's occlusion layer.
/// 10: a far stand-in's albedo carries no occlusion and its leaf mips
/// average in linear light; its occlusion rides in the depth atlas's blue,
/// and a crown tree's stand-in is a crown layer.
/// 11: generated stand-ins use indexed quads.
/// 12: indexed shape keys preserve custom normals at shared vertices.
pub const MODEL_GENERATOR_VERSION: u32 = 12;
pub use makepad_mesh_edit as mesh;

mod schema;
mod authoring_export;
mod scene;
pub use scene::*;

mod surface;
pub use surface::*;
pub use makepad_gltf::{GlbFurMaterial, GlbLamp, GlbOptics, GlbShading};

mod mesh_editing;
pub use mesh_editing::*;

mod rig_control;
pub use rig_control::*;

mod construction;
pub use construction::*;

mod morph_export;

mod delivery;

mod selection;
pub use selection::*;

mod review;
mod review_pose;
pub mod templates;
mod character_mesh;
pub mod character;
pub mod humanoid;
pub mod msdf_text;
pub use msdf_text::{msdf_text, msdf_text_metrics, MsdfTextSpec, MsdfTextImage, MsdfTextMetrics};
pub mod import;
mod program;
pub use program::*;
mod organic;
pub use organic::{BranchSpec, DisplaceNoise, DisplaceSpec, ScatterSpec, MAX_SCATTER_COUNT, MAX_SCATTER_TRIANGLES, MAX_LEAF_CARDS};
mod build_detail;
pub use build_detail::{CompileTimings, GeometryTimings, OperationTiming, ProgramBuildDetail, TextureGenerationTimer, TextureTiming, WeatheringTiming};
pub use review_pose::*;
