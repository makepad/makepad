#![forbid(unsafe_code)]

//! Decoders take packets in decode order and may give pictures in any order. A sink takes them in
//! presentation order. [`PresentationOrder`] sits between: it releases a picture once nothing can
//! still precede it, so B-frames come out in order without a fixed delay or a sorted batch.
//!
//! Nothing precedes a picture of time `p` once no packet inside the decoder has an earlier time
//! and the next packet to go in decodes at or after `p`: a packet is never shown before it is
//! decoded, so every later packet shows at or after its decode time.

use std::collections::VecDeque;

/// Pictures between a decoder and a sink, released in presentation order.
pub struct PresentationOrder<T> {
    /// Presentation times of packets inside the decoder, ascending.
    inside: Vec<i64>,
    /// Pictures out of the decoder that wait for an earlier one, ascending by time, then arrival.
    held: VecDeque<(i64, u64, T)>,
    arrivals: u64,
    /// A decoder that drops a packet never gives its picture; past this many held pictures the
    /// earliest goes anyway and the times before it are forgotten.
    max_held: usize,
}

impl<T> PresentationOrder<T> {
    pub fn new(max_held: usize) -> Self {
        Self { inside: Vec::new(), held: VecDeque::new(), arrivals: 0, max_held: max_held.max(1) }
    }

    /// A packet of presentation time `pts_ns` went into the decoder.
    pub fn submitted(&mut self, pts_ns: i64) {
        let at = self.inside.partition_point(|&t| t <= pts_ns);
        self.inside.insert(at, pts_ns);
    }

    /// A picture came out of the decoder.
    pub fn decoded(&mut self, pts_ns: i64, picture: T) {
        if let Ok(at) = self.inside.binary_search(&pts_ns) {
            self.inside.remove(at);
        }
        self.arrivals += 1;
        let key = (pts_ns, self.arrivals);
        let at = self.held.partition_point(|&(t, n, _)| (t, n) < key);
        self.held.insert(at, (pts_ns, self.arrivals, picture));
    }

    /// The packet of `pts_ns` gives no picture after all (it was dropped): nothing waits for it.
    pub fn forget(&mut self, pts_ns: i64) {
        if let Ok(at) = self.inside.binary_search(&pts_ns) {
            self.inside.remove(at);
        }
    }

    /// Gives every picture nothing can precede any more, earliest first. `horizon_ns` is the
    /// decode time of the next packet to go in (`i64::MAX` when there is none).
    pub fn release(&mut self, horizon_ns: i64, mut out: impl FnMut(i64, T)) {
        while let Some(&(pts, ..)) = self.held.front() {
            let blocked = self.inside.first().is_some_and(|&earliest| earliest < pts);
            if (blocked || pts > horizon_ns) && self.held.len() <= self.max_held {
                break;
            }
            if blocked {
                // The earlier packets gave no picture by now: they never will.
                self.inside.retain(|&t| t >= pts);
            }
            let (pts, _, picture) = self.held.pop_front().unwrap();
            out(pts, picture);
        }
    }

    /// The decoder was drained (end of stream or reconfiguration): gives everything, in order.
    pub fn drain(&mut self, mut out: impl FnMut(i64, T)) {
        self.inside.clear();
        while let Some((pts, _, picture)) = self.held.pop_front() {
            out(pts, picture);
        }
    }

    /// A seek: forgets what is inside and drops what is held. Returns how many pictures went.
    pub fn clear(&mut self) -> usize {
        self.inside.clear();
        let dropped = self.held.len();
        self.held.clear();
        dropped
    }

    /// Packets inside the decoder.
    pub fn inside(&self) -> usize {
        self.inside.len()
    }

    pub fn held(&self) -> usize {
        self.held.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// I0 P3 B1 B2 P6 B4 B5 in decode order, with (presentation, decode) times in frame units.
    const STREAM: [(i64, i64); 7] = [(0, -1), (3, 0), (1, 1), (2, 2), (6, 3), (4, 4), (5, 5)];

    fn horizon(next: usize) -> i64 {
        STREAM.get(next).map_or(i64::MAX, |&(_, dts)| dts)
    }

    #[test]
    fn b_frames_from_a_decoder_that_keeps_decode_order_come_out_in_presentation_order() {
        let mut order = PresentationOrder::new(8);
        let mut shown = Vec::new();
        // The decoder gives each picture one packet late, in decode order (no reordering of its own).
        let mut late = None;
        for (i, &(pts, _)) in STREAM.iter().enumerate() {
            order.submitted(pts);
            if let Some(previous) = late.replace(pts) {
                order.decoded(previous, previous);
            }
            order.release(horizon(i + 1), |pts, _| shown.push(pts));
            if i == 2 {
                assert_eq!(shown, [0], "P3 is out of the decoder but B1 and B2 still precede it");
            }
        }
        assert_eq!(shown, [0, 1, 2, 3, 4], "P6 waits for B5, still inside");
        order.decoded(late.unwrap(), late.unwrap());
        order.drain(|pts, _| shown.push(pts));
        assert_eq!(shown, [0, 1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn a_decoder_that_reorders_itself_is_passed_through_at_once() {
        let mut order = PresentationOrder::new(8);
        let mut shown = Vec::new();
        // Presentation order out: I0 after the first packet, B1 and B2 as they go in, P3 at the end.
        let outputs: [&[i64]; 4] = [&[0], &[], &[1], &[2]];
        for (i, &(pts, _)) in STREAM[..4].iter().enumerate() {
            order.submitted(pts);
            for &out in outputs[i] {
                order.decoded(out, out);
            }
            order.release(horizon(i + 1), |pts, _| shown.push(pts));
        }
        assert_eq!(shown, [0, 1, 2]);
        order.decoded(3, 3);
        order.release(horizon(4), |pts, _| shown.push(pts));
        assert_eq!((shown.as_slice(), order.inside(), order.held()), (&[0, 1, 2, 3][..], 0, 0));
    }

    #[test]
    fn a_dropped_packet_stops_holding_pictures_past_the_limit_and_a_seek_clears() {
        let mut order = PresentationOrder::new(2);
        let mut shown = Vec::new();
        for pts in 0..4 {
            order.submitted(pts);
        }
        // Packet 0 never gives a picture.
        for pts in 1..3 {
            order.decoded(pts, pts);
            order.release(i64::MAX, |pts, _| shown.push(pts));
        }
        assert!(shown.is_empty(), "two held pictures wait for packet 0");
        order.decoded(3, 3);
        order.release(i64::MAX, |pts, _| shown.push(pts));
        assert_eq!(shown, [1, 2, 3], "a third held picture gives up on packet 0");
        order.submitted(9);
        order.submitted(10);
        order.decoded(10, 10);
        order.release(i64::MAX, |pts, _| shown.push(pts));
        assert_eq!(order.held(), 1, "10 waits for 9");
        assert_eq!(order.clear(), 1);
        assert_eq!((order.inside(), order.held()), (0, 0));
    }
}
