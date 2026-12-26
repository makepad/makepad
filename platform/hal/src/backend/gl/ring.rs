//! The copies of a texture that gets uploads while frames sample it (`usage::APPEND_ONLY`),
//! since Android's GLES drivers copy such a texture whole before an upload can write to it.

use super::sys::GLuint;
use std::cell::Cell;
use std::rc::Rc;

/// We switch copies at most once per frame that draws the texture, so with three of them,
/// an upload writes one that the last two of those frames didn't sample.
pub(super) const COPIES: usize = 3;

pub(super) struct Ring {
    copies: Vec<TexCopy>,
    /// the copy frames sample, which has every upload
    current: usize,
    /// a frame drew the current copy since its last upload
    pub is_drawn: Cell<bool>,
    /// the most bytes a copy's missed uploads take up: as many as the texture
    max_missed_bytes: u64,
}

struct TexCopy {
    name: GLuint,
    /// the uploads that only went to other copies, oldest first: each one's rect and rows
    missed: Vec<([u32; 4], Rc<Vec<u8>>)>,
}

impl TexCopy {
    fn catch_up(&mut self, write: &mut impl FnMut(GLuint, [u32; 4], &[u8])) {
        for (rect, rows) in self.missed.drain(..) {
            write(self.name, rect, &rows);
        }
    }
}

impl Ring {
    pub fn new(names: &[GLuint], texture_bytes: u64) -> Self {
        let copies = names.iter().map(|&name| TexCopy { name, missed: Vec::new() }).collect();
        Self { copies, current: 0, is_drawn: Cell::new(false), max_missed_bytes: texture_bytes }
    }

    pub fn names(&self) -> Vec<GLuint> {
        self.copies.iter().map(|copy| copy.name).collect()
    }

    /// Writes `rect` through `write(copy, rect, rows)`: to the current copy, or to the next one
    /// once a frame drew that. Returns the copy that frames sample from now on.
    pub fn upload(&mut self, rect: [u32; 4], rows: Vec<u8>, mut write: impl FnMut(GLuint, [u32; 4], &[u8])) -> GLuint {
        if self.is_drawn.replace(false) {
            self.current = (self.current + 1) % self.copies.len();
            self.copies[self.current].catch_up(&mut write);
        }
        let current = self.copies[self.current].name;
        write(current, rect, &rows);
        let rows = Rc::new(rows);
        let [x, y, w, h] = rect;
        for copy in self.copies.iter_mut().filter(|copy| copy.name != current) {
            // this upload replaces the missed ones it covers
            copy.missed.retain(|([mx, my, mw, mh], _)| x > *mx || y > *my || x + w < mx + mw || y + h < my + mh);
            copy.missed.push((rect, rows.clone()));
            if copy.missed.iter().map(|(_, rows)| rows.len() as u64).sum::<u64>() > self.max_missed_bytes {
                copy.catch_up(&mut write);
            }
        }
        current
    }
}
