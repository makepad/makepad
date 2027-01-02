//! Decoded pictures on their way out: from decode order to output order (H.264 C.4), in NV12 buffers
//! that go round.

use alloc::{collections::VecDeque, vec, vec::Vec};

struct Picture<M> {
    poc: i32,
    meta: M,
    nv12: Vec<u8>,
}

/// One session's pictures. `M` is what the caller tells of a picture beside its pixels.
pub struct AvdOutputQueue<M> {
    /// Pictures of the running sequence that one still to come may precede.
    waiting: Vec<Picture<M>>,
    /// Pictures in output order.
    ready: VecDeque<Picture<M>>,
    /// Buffers of pictures handed out, all of `len` bytes.
    spare: Vec<Vec<u8>>,
    /// The size of the picture decoded last.
    len: usize,
}

impl<M> Default for AvdOutputQueue<M> {
    fn default() -> Self {
        Self { waiting: Vec::new(), ready: VecDeque::new(), spare: Vec::new(), len: 0 }
    }
}

impl<M: Copy> AvdOutputQueue<M> {
    /// A picture of `len` bytes has decoded. One that `starts_order` comes after all before it, of which
    /// those still waiting come out now, or never if it also `drops_waiting`.
    pub fn start_picture(&mut self, starts_order: bool, drops_waiting: bool, len: usize) {
        if len != self.len {
            // Another size is another resolution, whose buffers are of no more use.
            self.len = len;
            self.spare.clear();
        }
        if starts_order && drops_waiting {
            while let Some(picture) = self.waiting.pop() { self.recycle(picture.nv12); }
        } else if starts_order {
            self.release_all();
        }
    }

    /// Keeps a buffer for a picture to come, unless those have another size by now.
    fn recycle(&mut self, nv12: Vec<u8>) {
        if nv12.len() == self.len { self.spare.push(nv12); }
    }

    /// No picture to come precedes those waiting: the stream ends, or its picture order starts over.
    pub fn release_all(&mut self) {
        self.release_past(0);
    }

    fn release_past(&mut self, depth: usize) {
        while self.waiting.len() > depth {
            let first = (0..self.waiting.len()).min_by_key(|&i| self.waiting[i].poc).unwrap_or(0);
            self.ready.push_back(self.waiting.remove(first));
        }
    }

    /// Whether a picture decoded now is the next one out, so that it needs no buffer here. `depth` is
    /// the `reorder_depth` of the picture's own SPS.
    pub fn is_next(&self, poc: i32, depth: usize) -> bool {
        self.ready.is_empty() && self.waiting.len() == depth && self.waiting.iter().all(|p| poc < p.poc)
    }

    /// A buffer for the picture just decoded, with unspecified contents, for [`Self::push`].
    pub fn buffer(&mut self) -> Vec<u8> {
        self.spare.pop().unwrap_or_else(|| vec![0; self.len])
    }

    /// Takes in a decoded picture. A sequence with a smaller depth than the one before lets go of all
    /// that it does not have to keep.
    pub fn push(&mut self, poc: i32, meta: M, nv12: Vec<u8>, depth: usize) {
        self.waiting.push(Picture { poc, meta, nv12 });
        self.release_past(depth);
    }

    /// Copies the next picture to `out` and gives its size; 0 without one. When `out` is too small
    /// the picture stays, and the size it needs is the error. Either way `meta` tells of it.
    pub fn pop_into(&mut self, out: &mut [u8], meta: &mut M) -> Result<usize, usize> {
        let Some(front) = self.ready.front() else { return Ok(0) };
        *meta = front.meta;
        let len = front.nv12.len();
        let Some(out) = out.get_mut(..len) else { return Err(len) };
        out.copy_from_slice(&front.nv12);
        if let Some(picture) = self.ready.pop_front() {
            self.recycle(picture.nv12);
        }
        Ok(len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A session's output side as the engine drives it: every picture decodes into 4 bytes times its
    /// rendition, `out` has room for all of them, and each call hands out one picture.
    #[derive(Default)]
    struct Session {
        queue: AvdOutputQueue<u32>,
        shown: Vec<u32>,
        direct: usize,
    }

    impl Session {
        fn decode(&mut self, id: u32, starts: bool, poc: i32, depth: usize, len: usize) {
            self.queue.start_picture(starts, false, len);
            if self.queue.is_next(poc, depth) {
                self.direct += 1;
                return self.shown.push(id);
            }
            let mut nv12 = self.queue.buffer();
            nv12.fill(id as u8);
            self.queue.push(poc, id, nv12, depth);
            self.drain();
        }

        fn drain(&mut self) {
            let (mut out, mut id) = ([0; 64], 0);
            while let Ok(len @ 1..) = self.queue.pop_into(&mut out, &mut id) {
                assert!(out[..len].iter().all(|&b| b == id as u8), "picture {id} has its own pixels");
                self.shown.push(id);
            }
        }

        fn end(&mut self) {
            self.queue.release_all();
            self.drain();
        }
    }

    #[test]
    fn renditions_of_any_depth_follow_each_other_in_order() {
        // POCs in decode order, each with the depth it takes.
        let plain: &[i32] = &[0, 2, 4, 6, 8];
        let bipredicted: &[i32] = &[0, 4, 2, 8, 6];
        let pyramid: &[i32] = &[0, 8, 4, 2, 6];
        for order in [[(plain, 0), (pyramid, 2), (bipredicted, 1), (plain, 0)], [(pyramid, 2), (plain, 0), (pyramid, 4), (bipredicted, 1)]] {
            let mut session = Session::default();
            for (i, (pocs, depth)) in order.into_iter().enumerate() {
                for &poc in pocs {
                    session.decode((i as i32 * 10 + poc) as u32, poc == 0, poc, depth, 4 * (i + 1));
                    // Never more pictures held than this rendition asks for: a deeper one before it
                    // leaves no delay behind.
                    assert!(session.queue.waiting.len() <= depth && session.queue.ready.is_empty());
                }
            }
            session.end();
            let wanted: Vec<u32> = (0..4).flat_map(|i| (0..5).map(move |n| i * 10 + n * 2)).collect();
            assert_eq!(session.shown, wanted);
        }
    }

    #[test]
    fn a_smaller_depth_within_a_sequence_lets_go_at_once() {
        let mut session = Session::default();
        for poc in [0, 2, 4] { session.decode(poc as u32, poc == 0, poc, 3, 4); }
        assert!(session.shown.is_empty());
        session.decode(6, false, 6, 1, 4);
        assert_eq!(session.shown, [0, 2, 4]);
        session.end();
        assert_eq!(session.shown, [0, 2, 4, 6]);
    }

    #[test]
    fn buffers_go_round_until_the_size_changes() {
        let mut session = Session::default();
        for i in 0..40 {
            // I P B P B: every B goes straight out.
            let poc = if i == 0 { 0 } else if i % 2 == 1 { 2 * i + 2 } else { 2 * i - 2 };
            session.decode(poc as u32, i == 0, poc, 1, 8);
            assert!(session.queue.spare.len() + session.queue.waiting.len() <= 2, "picture {i}");
        }
        assert_eq!(session.direct, 19);
        let first = session.queue.spare[0].as_ptr();
        let again = session.queue.buffer();
        assert_eq!(again.as_ptr(), first);
        session.queue.spare.push(again);
        session.queue.start_picture(false, false, 16);
        assert!(session.queue.spare.is_empty(), "the old size is given back");
        assert_eq!(session.queue.buffer().len(), 16);
    }

    /// Four pictures of a deep rendition wait when a smaller one without reordering starts, which never
    /// asks for a buffer: the big ones go as their pictures come out.
    #[test]
    fn a_smaller_rendition_leaves_no_big_buffers_behind() {
        const BIG: usize = 48;
        let mut session = Session::default();
        for i in 0..12 { session.decode(i, i == 0, i as i32 * 2, 4, BIG); }
        assert_eq!((session.shown.len(), session.queue.waiting.len()), (8, 4));
        assert!(!session.queue.spare.is_empty());
        for i in 12..20 {
            session.decode(i, i == 12, (i as i32 - 12) * 2, 0, 12);
            assert!(session.queue.waiting.is_empty() && session.queue.spare.iter().all(|b| b.len() == 12), "picture {i}");
        }
        session.end();
        assert!(session.shown.iter().copied().eq(0..20));
    }

    /// Pictures already on their way out are not those an IDR can drop.
    #[test]
    fn an_idr_can_drop_the_pictures_that_wait() {
        let mut session = Session::default();
        for id in 0..5 { session.decode(id, id == 0, id as i32 * 2, 2, 4); }
        assert_eq!(session.shown, [0, 1, 2]);
        let mut nv12 = session.queue.buffer();
        nv12.fill(9);
        session.queue.push(1, 9, nv12, 2);
        session.queue.start_picture(true, true, 4);
        assert_eq!((session.queue.waiting.len(), session.queue.ready.len()), (0, 1));
        assert_eq!(session.queue.spare.len(), 2, "their buffers go round");
        for id in 10..13 { session.decode(id, false, id as i32, 2, 4); }
        session.end();
        assert_eq!(session.shown, [0, 1, 2, 9, 10, 11, 12]);

        // Those of another resolution do not.
        session.decode(20, true, 0, 1, 4);
        session.queue.start_picture(true, true, 8);
        assert!(session.queue.waiting.is_empty() && session.queue.spare.is_empty());
    }

    #[test]
    fn a_picture_waits_for_an_output_it_fits_in() {
        let mut queue = AvdOutputQueue::default();
        queue.start_picture(true, false, 6);
        let mut nv12 = queue.buffer();
        nv12.fill(7);
        queue.push(0, 'a', nv12, 0);
        let (mut small, mut large, mut meta) = ([0; 5], [0; 8], ' ');
        assert_eq!((queue.pop_into(&mut small, &mut meta), meta), (Err(6), 'a'));
        assert!(!queue.is_next(2, 0), "the picture kept goes first");
        assert_eq!((queue.pop_into(&mut large, &mut meta), large), (Ok(6), [7, 7, 7, 7, 7, 7, 0, 0]));
        assert_eq!(queue.pop_into(&mut large, &mut meta), Ok(0));
    }
}
