//! A BVH that fragment shaders can walk, with a CPU twin: a binned-SAH BVH2 flattened into a
//! THREADED (skip-link) layout, traversed with no stack and no local arrays.
//!
//! Why threaded: it makes bounded-stack overflow structurally impossible on every backend. A
//! threaded BVH visits nodes in DFS order: a HIT of an interior box falls through to the next node
//! (`i + 1` = its first child), a MISS jumps the whole subtree via the node's `skip` link. Leaves
//! test their primitives inline and continue at `i + 1` either way. One `u32` of state, zero arrays.
//!
//! Texels (2 per node):
//!
//! ```text
//! T0 = (bmin.x, bmin.y, bmin.z, code)   code < 0: leaf (see below), else interior
//! T1 = (bmax.x, bmax.y, bmax.z, skip)   skip = next DFS index if the box misses
//! ```
//!
//! A leaf stores `code = -count` and `skip = first`. Interior nodes store a non-negative code and
//! their DFS skip link in `skip`. Keeping `first` as a plain f32 integer, instead of packing
//! `first << 3 | count`, extends the exact encoding from 2^21 to the f32 integer limit of 2^24
//! primitives.
//!
//! One build serves three walks, each a CPU function and a Splash shader function that agree:
//!
//! * [`coplanar`]: for path tracing models whose faces coincide.
//! * [`realtime::TriBvh`]: small meshes with baked light, traced every frame.
//! * [`realtime::BoxBvh`]: oriented boxes, traced every frame.

#![forbid(unsafe_code)]

pub mod coplanar;
mod ray;
pub mod realtime;
mod shader;
mod tree;

pub use ray::{RayPrep, Tri};
pub use shader::register;
pub use tree::{leaf_code, node_texels, nodes_facing, FlatNode};

#[cfg(test)]
extern crate self as makepad_ray_bvh;
#[cfg(test)]
#[path = "../tests/fixtures/mod.rs"]
mod fixtures;
