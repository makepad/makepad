// makepad-csg-sdf: Signed Distance Field meshing via dual contouring
//
// Provides an SDF trait, primitive shapes, boolean combinators (including
// smooth/blobby union with a "gloopiness" parameter), and a sparse,
// surface-following dual-contouring mesher that converts any SDF into a
// closed TriMesh usable with the rest of the CSG stack.

mod bounded;
pub mod bounds;
pub mod chunks;
pub mod clay;
pub mod clay_regen;
pub mod clay_weld;
mod extent;
pub mod lipschitz;
mod combinators;
mod field_mesh;
pub mod grid;
pub mod links;
pub mod mesh_field;
pub mod plan;
pub mod regions;
mod primitives;
mod sdf;
mod shape;
mod splash_field;
pub mod strokes;
pub mod surface_mesh;
pub mod texture;
pub mod sketches;
pub mod tubes;

pub use bounds::{changed, changed_within, changes, cull, culls_alike, cut, cut_within, deform_bounds, node_bounds, reaches, same, slopes, tight_bounds, window, Bounds, Cut, Slopes, Window, WindowChange};
pub use chunks::{Chunk, Chunks};
pub use combinators::*;
pub use extent::{shape_bottom, shape_bounds, shape_bounds_after, surface_bounds, Bottom, Extent, ProofWork, SideProof};
pub use lipschitz::{has_sculpt, Clearance};
pub use links::{LinkLoop, Links};
pub use field_mesh::{default_cell, mesh_field, sdf_to_mesh};
pub use surface_mesh::meshes_built;
pub use primitives::*;
pub use sdf::{Ball, Hints, Sdf3, HINT_BALLS};
pub use shape::{distance, distance_id, distance_many, distance_slot, part_id, stretched, transform_out_of, TAPER_MIN, quat_from_degrees, quat_rotate, transform_into, SdfDeform, SdfKernel, SdfMaterial, SdfNode, SdfOp, SdfPlace, SdfShape, SdfSplat};
pub use grid::SdfGrid;
pub use splash_field::{SdfSplashExpr, SplashPoint, GRID_INPUT, GRID_PARAM, MAX_LIFTED};
pub use texture::{SdfTexture, TexProject};
pub use sketches::{Form as SketchForm, SketchSolid};
pub use tubes::{TubeCurve, Tubes};
