#![cfg_attr(relax, relax(hot))]

pub mod bvh;
pub mod mesh;
pub mod obj;
pub mod stl;
pub mod subdiv;
pub mod tags;
pub mod validate;
pub mod volume;

pub use bvh::{mesh_min_distance, seg_seg_closest, tri_tri_distance, tri_tri_intersect, MeshDistance, TriIntersection};
pub use mesh::*;
pub use tags::transfer_tags;
pub use validate::*;
pub use volume::*;
