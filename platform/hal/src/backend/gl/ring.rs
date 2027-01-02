//! Several GL copies of one [`usage::APPEND_ONLY`](crate::types::usage::APPEND_ONLY) texture. GLES
//! has no unsynchronized texture upload: writing a few rows of a texture a frame in flight still
//! samples makes a tiled GPU's driver copy the whole texture first, or wait for that frame. The
//! ring writes to a copy no recent frame sampled instead, and brings it up to date when its turn comes.

use super::sys::GLuint;
use crate::ledger::Charge;
use std::cell::Cell;
use std::rc::Rc;

/// One copy to write while two frames are in flight. With more frames in flight a write may still
/// meet a sampled copy, which costs what it does without a ring and is as correct.
pub(super) const COPIES: usize = 3;

pub(super) struct Ring {
    copies: Vec<TexCopy>,
    /// the copy that holds every upload, which draws sample
    current: usize,
    /// a draw sampled the current copy since it became current
    pub is_drawn: Cell<bool>,
    /// the most upload bytes a copy may lag behind by: the size of the texture
    max_missed_bytes: usize,
    /// the copies past the first, which the texture's own ledger row does not count
    _charge: Charge,
}

struct TexCopy {
    name: GLuint,
    /// the uploads this copy lacks, oldest first
    missed: Vec<([u32; 4], Rc<Vec<u8>>)>,
}

impl TexCopy {
    fn catch_up(&mut self, write: &mut impl FnMut(GLuint, [u32; 4], &[u8])) {
        for (rect, rows) in self.missed.drain(..) { write(self.name, rect, &rows); }
    }
}

fn contains([ox, oy, ow, oh]: [u32; 4], [x, y, w, h]: [u32; 4]) -> bool {
    let end = |at: u32, len: u32| u64::from(at) + u64::from(len);
    ox <= x && oy <= y && end(ox, ow) >= end(x, w) && end(oy, oh) >= end(y, h)
}

impl Ring {
    /// `names`: textures of the same storage, of which the first is current.
    pub fn new(names: impl IntoIterator<Item = GLuint>, texture_bytes: u64, charge: Charge) -> Self {
        let copies = names.into_iter().map(|name| TexCopy { name, missed: Vec::new() }).collect();
        Self { copies, current: 0, is_drawn: Cell::new(false), max_missed_bytes: texture_bytes as usize, _charge: charge }
    }

    pub fn names(&self) -> Vec<GLuint> {
        self.copies.iter().map(|copy| copy.name).collect()
    }

    /// Uploads `rows` to `rect` through `write` (texture, rect, rows) and returns the texture that
    /// draws sample from now on.
    pub fn upload(&mut self, rect: [u32; 4], rows: Vec<u8>, mut write: impl FnMut(GLuint, [u32; 4], &[u8])) -> GLuint {
        if self.is_drawn.replace(false) {
            self.current = (self.current + 1) % self.copies.len();
            self.copies[self.current].catch_up(&mut write);
        }
        let current = self.copies[self.current].name;
        write(current, rect, &rows);
        let rows = Rc::new(rows);
        for copy in self.copies.iter_mut().filter(|copy| copy.name != current) {
            // an earlier upload this one covers whole need not be replayed
            copy.missed.retain(|(missed, _)| !contains(rect, *missed));
            copy.missed.push((rect, rows.clone()));
            if copy.missed.iter().map(|(_, rows)| rows.len()).sum::<usize>() > self.max_missed_bytes {
                copy.catch_up(&mut write);
            }
        }
        current
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::{Pool, Pools};
    use std::collections::HashMap;
    use std::sync::Arc;

    const W: u32 = 4;
    const H: u32 = 4;

    /// A 4x4 texture of one byte per texel behind each name, and which of them were written.
    #[derive(Default)]
    struct Device { texels: HashMap<GLuint, [u8; 16]>, written: Vec<GLuint> }

    impl Device {
        fn upload(&mut self, ring: &mut Ring, rect: [u32; 4], value: u8) -> GLuint {
            self.written.clear();
            ring.upload(rect, vec![value; (rect[2] * rect[3]) as usize], |name, [x, y, w, h], rows| {
                self.written.push(name);
                let texels = self.texels.entry(name).or_default();
                for row in 0..h {
                    for column in 0..w { texels[((y + row) * W + x + column) as usize] = rows[(row * w + column) as usize]; }
                }
            })
        }
    }

    fn ring(pools: &Arc<Pools>) -> Ring {
        Ring::new([7, 8, 9], u64::from(W * H), pools.charge(Pool::TextureCopies, 32))
    }

    #[test]
    fn uploads_leave_the_sampled_copy_alone_and_every_new_one_is_whole() {
        let pools = Arc::new(Pools::default());
        let (mut ring, mut device, mut expected) = (ring(&pools), Device::default(), [0u8; 16]);
        let rects = [[0, 0, 4, 1], [0, 1, 4, 1], [0, 1, 4, 2], [1, 3, 2, 1], [0, 0, 4, 1], [3, 3, 1, 1], [0, 3, 1, 1]];
        let mut sampled = Vec::new();
        for (i, rect) in rects.into_iter().enumerate() {
            let value = i as u8 + 1;
            let current = device.upload(&mut ring, rect, value);
            for y in rect[1]..rect[1] + rect[3] {
                for x in rect[0]..rect[0] + rect[2] { expected[(y * W + x) as usize] = value; }
            }
            assert_eq!(device.texels[&current], expected, "upload {i}: the copy draws sample holds every upload");
            for recent in sampled.iter().rev().take(COPIES - 1) {
                assert!(!device.written.contains(recent), "upload {i} wrote texture {recent}, which the last two frames sample");
            }
            ring.is_drawn.set(true);
            sampled.push(current);
        }
        assert_eq!(sampled, [7, 8, 9, 7, 8, 9, 7]);
        // without a draw in between uploads stay on the copy they are on
        ring.is_drawn.set(false);
        assert_eq!(device.upload(&mut ring, [0, 0, 1, 1], 99), 7);
    }

    #[test]
    fn what_a_copy_misses_stays_within_the_size_of_the_texture() {
        let pools = Arc::new(Pools::default());
        let (mut ring, mut device) = (ring(&pools), Device::default());
        let missed = |ring: &Ring| ring.copies.iter().map(|c| c.missed.iter().map(|(_, r)| r.len()).sum::<usize>()).max().unwrap();
        // the same row again and again replaces itself
        for value in 0..50 { device.upload(&mut ring, [0, 2, 4, 1], value); }
        assert_eq!(missed(&ring), 4);
        // overlapping rects that never cover each other are written out once they add up
        for i in 0..50 {
            device.upload(&mut ring, if i % 2 == 0 { [0, 0, 3, 3] } else { [1, 1, 3, 3] }, i);
            assert!(missed(&ring) <= (W * H) as usize);
        }
        assert_eq!(pools.bytes(Pool::TextureCopies), 32);
        drop(ring);
        assert_eq!(pools.bytes(Pool::TextureCopies), 0, "the copies' bytes go with the ring");
    }
}
