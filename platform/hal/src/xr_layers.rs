//! Optional compositor inputs for one stereo frame. Only little-endian bytes and session
//! texture IDs cross the HAL command boundary. GPU handles stay on the backend.
use crate::{buffers::Wire, Id};

pub const MAX_XR_QUADS: usize = 8;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Quad {
    pub texture: Id,
    pub revision: u64,
    pub pose: [f32; 7],
    pub size_m: [f32; 2],
    pub alpha_blend: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Layers {
    pub quads: [Quad; MAX_XR_QUADS],
    pub depth: Id,
    pub planes: [f32; 2],
    pub motion: Id,
    pub warp_depth: Id,
    pub warp_planes: [f32; 2],
    pub delta_pose: [f32; 7],
}

impl Wire for Layers {
    const SIZE: usize = 68 + MAX_XR_QUADS * 56;
    fn write(&self, out: &mut Vec<u8>) {
        let mut word = |v: u32| out.extend_from_slice(&v.to_le_bytes());
        for id in [self.depth, self.motion, self.warp_depth] {
            word(id.index);
            word(id.gen);
        }
        for f in self.planes.into_iter().chain(self.warp_planes).chain(self.delta_pose) { word(f.to_bits()); }
        for q in &self.quads {
            word(q.texture.index);
            word(q.texture.gen);
            word(q.revision as u32);
            word((q.revision >> 32) as u32);
            for f in q.pose.into_iter().chain(q.size_m) { word(f.to_bits()); }
            word(q.alpha_blend as u32);
        }
    }

    fn read(b: &[u8]) -> Self {
        let mut words = b.chunks_exact(4).map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]));
        let mut word = || words.next().unwrap();
        Self {
            depth: Id::new(word(), word()),
            motion: Id::new(word(), word()),
            warp_depth: Id::new(word(), word()),
            planes: std::array::from_fn(|_| f32::from_bits(word())),
            warp_planes: std::array::from_fn(|_| f32::from_bits(word())),
            delta_pose: std::array::from_fn(|_| f32::from_bits(word())),
            quads: std::array::from_fn(|_| Quad {
                texture: Id::new(word(), word()),
                revision: word() as u64 | (word() as u64) << 32,
                pose: std::array::from_fn(|_| f32::from_bits(word())),
                size_m: std::array::from_fn(|_| f32::from_bits(word())),
                alpha_blend: word() != 0,
            }),
        }
    }
}

/// Positions in tracking metres followed by an xyzw unit quaternion.
pub fn valid_pose(pose: [f32; 7]) -> bool {
    pose.iter().all(|v| v.is_finite()) && (pose[3..].iter().map(|x| x * x).sum::<f32>() - 1.0).abs() < 0.001
}

pub fn valid_planes([near, far]: [f32; 2]) -> bool {
    near > 0.0 && far > 0.0 && near != far
}

pub fn focus_depth(metres: f32, [near, far]: [f32; 2]) -> f32 {
    let z = metres.clamp(near * 1.01, far * 0.99);
    far * (z - near) / (z * (far - near))
}

/// The two eye subresources must cover the entire image without overlap.
pub fn eye_extent(width: u32, height: u32, layers: u32) -> Option<[u32; 2]> {
    if width == 0 || height == 0 { return None; }
    match layers {
        1 if width % 2 == 0 => Some([width / 2, height]),
        2 => Some([width, height]),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compositor_inputs_keep_slots_and_generations() {
        let pose = [1., 2., 3., 0., 0., 0., 1.];
        let layers = Layers {
            depth: Id::new(1, 3), motion: Id::new(2, 4), warp_depth: Id::new(4, 5),
            planes: [0.1, 100.], warp_planes: [0.02, 10.], delta_pose: pose,
            quads: std::array::from_fn(|slot| Quad {
                texture: Id::new(10 + slot as u32, 99), revision: u64::MAX - slot as u64,
                pose, size_m: [0.1, 0.2], alpha_blend: slot % 2 == 0,
            }),
        };
        let mut bytes = Vec::new();
        layers.write(&mut bytes);
        assert_eq!(bytes.len(), Layers::SIZE);
        assert_eq!(Layers::read(&bytes), layers);
        bytes.pop();
        assert_eq!(crate::buffers::read_items::<Layers>(&bytes, 1).count(), 0);
        assert!(valid_pose(pose));
        assert!(!valid_pose([0.; 7]));
        assert!(!valid_pose([f32::NAN; 7]));
    }

    #[test]
    fn depth_planes_and_stereo_layouts() {
        let planes = [0.1, 100.];
        assert!(valid_planes(planes) && valid_planes([100., 0.1]));
        assert!(valid_planes([0.1, f32::INFINITY]));
        assert!(!valid_planes([0.0, 1.]) && !valid_planes([1., 1.]) && !valid_planes([f32::NAN, 1.]));
        let d = focus_depth(2., planes);
        assert!((d - 0.9509509).abs() < 1e-6);
        assert!(focus_depth(0., planes) > 0. && focus_depth(200., planes) < 1.);
        assert_eq!(eye_extent(2048, 768, 1), Some([1024, 768]));
        assert_eq!(eye_extent(1024, 768, 2), Some([1024, 768]));
        assert_eq!(eye_extent(1025, 768, 1), None);
        assert_eq!(eye_extent(1024, 768, 3), None);
    }
}
