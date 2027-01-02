// SPDX-License-Identifier: MIT OR Apache-2.0
//! Copies between colour images. Those are linear, so the CPU moves them as rows of bytes, in
//! queue order once the GPU is done with both ends.
#![forbid(unsafe_code)]
use super::*;

pub(super) struct ImageCopy {
    /// The hazard keys of the memory it reads and writes. An import's is its owner's.
    pub src: u64,
    pub dst: u64,
    /// The first texel's VA in each image, and the bytes from one row to the next.
    from: (u64, u64),
    to: (u64, u64),
    row: usize,
    rows: u32,
}

impl ImageCopy {
    /// `None` for what an image has no storage for (levels, layers, depth slices), GPU-tiled depth
    /// planes, two formats, texels outside an image, and rectangles that share memory.
    pub(super) fn new(src: &Texture, dst: &Texture, p: &TextureCopyParams) -> Option<Self> {
        let ([x, y, z], [u, v, t], [w, h, d]) = (p.src_origin, p.dst_origin, p.extent);
        if [p.src_mip, p.src_layer, z, p.dst_mip, p.dst_layer, t] != [0; 6] || d != 1 || w == 0 || h == 0 { return None; }
        if src.zls.is_some() || dst.zls.is_some() || src.format != dst.format { return None; }
        // Every texture of one allocation is the whole image, so its texels compare by position.
        if src.hazard == dst.hazard && x.abs_diff(u) < w && y.abs_diff(v) < h { return None; }
        let texel = src.surface.format().bytes_per_pixel();
        let start = |image: &Texture, x: u32, y: u32| {
            let inside = x.checked_add(w)? <= image.desc.width && y.checked_add(h)? <= image.desc.height;
            let stride = u64::from(image.surface.stride_bytes());
            inside.then(|| (image.range.va + u64::from(y) * stride + u64::from(x) * u64::from(texel), stride))
        };
        Some(Self { src: src.hazard, dst: dst.hazard, from: start(src, x, y)?, to: start(dst, u, v)?,
            row: w as usize * texel as usize, rows: h })
    }
}

impl<M: AgxMmio, R: UatMemory, T: GfxRtkitTransport, S: AgxScanoutTarget> Core<M, R, T, S> {
    /// No pass in flight may touch the destination or write the source.
    pub(super) fn copy_image(&mut self, c: &ImageCopy) -> Result<(), String> {
        let mut texels = vec![0; c.row];
        for i in 0..u64::from(c.rows) {
            self.device.read(c.from.0 + i * c.from.1, &mut texels)?;
            self.device.write(c.to.0 + i * c.to.1, &texels)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::tests::{core, TestCore, CLOCK};
    use crate::mock::Peer;
    use apple_agx::apple9::Apple9Background;

    const A: Id = Id { index: 1, gen: 1 };
    const B: Id = Id { index: 2, gen: 1 };
    const C: Id = Id { index: 3, gen: 1 };

    /// A desktop session and an app's, whose work goes through the two queues.
    struct Rig { core: TestCore, peer: Peer, world: World, desktop: u32, app: u32 }

    impl Rig {
        fn new() -> Self {
            let peer = Peer::new();
            let (mut core, mut world) = (core(&peer, []), World::new());
            let [desktop, app] = [1, 2].map(|key| world.open_session(key, 0, false, 1.0));
            core.active_session = Some(desktop);
            Self { core, peer, world, desktop, app }
        }

        /// An 8x4 image of `sid`.
        fn image(&mut self, sid: u32, id: Id, format: u32) {
            let mut t = TextureObj { format, w: 8, h: 4, depth: 1, mips: 1, usage: usage::SAMPLED | usage::RENDER_TARGET,
                bytes: 0, imported: false, uploaded: 0, lent: None };
            self.core.texture_create(self.world.session_mut(sid).unwrap(), id, &mut t).unwrap();
        }

        /// `id` of `to` becomes a second view of the memory of `from`'s texture.
        fn import(&mut self, (from, owned): (u32, Id), (to, id): (u32, Id)) {
            self.core.texture_share(self.world.session_mut(from).unwrap(), owned);
            let handle = self.core.shares[&self.texture(from, owned).hazard].handle;
            self.core.texture_import(self.world.session_mut(to).unwrap(), id, handle, texture_handle::NATIVE).unwrap();
        }

        fn upload(&mut self, sid: u32, id: Id, rect: [u32; 4], texels: &[u8]) {
            let (s, core) = (self.world.session_mut(sid).unwrap(), &mut self.core);
            let t = TextureObj { format: 0, w: 8, h: 4, depth: 1, mips: 1, usage: 0, bytes: 0, imported: false, uploaded: 0, lent: None };
            core.texture_update(s, id, &t, 0, rect, 0, texels);
        }

        /// Whether the copy was taken. One refused queues nothing.
        fn copy(&mut self, sid: u32, src: Id, dst: Id, p: TextureCopyParams) -> bool {
            let (s, queued) = (self.world.session_mut(sid).unwrap(), self.core.commands.serial);
            let bad = s.stats.bad_args;
            self.core.texture_copy(s, src, dst, &p);
            let taken = self.core.commands.serial > queued;
            assert_eq!(s.stats.bad_args > bad, !taken);
            taken
        }

        fn texture(&self, sid: u32, id: Id) -> &Texture { self.core.resources.textures.get(&(sid, id)).unwrap() }

        /// The image's texels, whatever is still queued or in flight.
        fn texels(&self, sid: u32, id: Id) -> Vec<u8> {
            let t = self.texture(sid, id);
            let row = 8 * t.surface.format().bytes_per_pixel() as usize;
            (0..4).flat_map(|y| self.peer.bytes(t.range.va + y * u64::from(t.surface.stride_bytes()), row)).collect()
        }

        /// Queues a pass of `sid` that samples `reads` and draws into `target`.
        fn pass(&mut self, sid: u32, reads: &[Id], target: Id) {
            let (surface, written) = { let t = self.texture(sid, target); (t.surface, t.hazard) };
            let reads: Vec<_> = reads.iter().map(|&id| self.texture(sid, id).hazard).collect();
            let mut pass = pass::fill(&mut self.core.device, &surface, Apple9Background::Clear([0.; 4])).unwrap();
            (pass.window, pass.reads, pass.writes) = (false, reads, vec![written]);
            self.core.enqueue(sid == self.desktop, Command::Pass(sid, pass));
        }

        /// Queues a pass of the app that draws into its `target` but cannot be published before pass
        /// `n`, the next one, retired: the app's own upload, first in its queue, waits for that.
        fn unpublished_pass(&mut self, n: u32, sampled: Id, scratch: Id, target: Id) {
            self.pass(self.app, &[sampled], scratch);
            self.settle();
            assert_eq!(self.peer.kicks(), n);
            self.upload(self.app, sampled, [0, 0, 1, 1], &[9; 4]);
            self.pass(self.app, &[], target);
        }

        fn read(&mut self, sid: u32, id: Id) {
            self.core.texture_readback(self.world.session_mut(sid).unwrap(), id, 1, [0, 0, 8, 4]);
        }

        /// The texels of the readbacks answered since the last call.
        fn answers(&mut self) -> Vec<Vec<u8>> {
            self.core.done.drain(..).filter_map(|d| match d { Done::Readback { pixels, .. } => pixels, _ => None }).collect()
        }

        fn settle(&mut self) {
            while self.core.service() {}
            assert_eq!(self.core.fault, None);
        }

        fn retire(&mut self, n: u32) {
            self.peer.retire(n);
            self.settle();
        }

        fn end(mut self) {
            self.core.before_exit();
            assert_eq!(self.peer.live_pages(), 0);
        }
    }

    fn part(from: [u32; 2], to: [u32; 2], extent: [u32; 2]) -> TextureCopyParams {
        TextureCopyParams { src_mip: 0, src_layer: 0, src_origin: [from[0], from[1], 0], dst_mip: 0, dst_layer: 0,
            dst_origin: [to[0], to[1], 0], extent: [extent[0], extent[1], 1] }
    }

    fn whole() -> TextureCopyParams { part([0, 0], [0, 0], [8, 4]) }

    fn pattern(texel: usize) -> Vec<u8> { (1..=32 * texel).map(|i| i as u8).collect() }

    /// `into` once the texels of `from` are copied by `p`.
    fn expected(from: &[u8], into: &[u8], p: &TextureCopyParams) -> Vec<u8> {
        let texel = from.len() / 32;
        let mut out = into.to_vec();
        for y in 0..p.extent[1] {
            let at = |[x, top, _]: [u32; 3]| ((top + y) * 8 + x) as usize * texel;
            let (src, dst, n) = (at(p.src_origin), at(p.dst_origin), p.extent[0] as usize * texel);
            out[dst..dst + n].copy_from_slice(&from[src..src + n]);
        }
        out
    }

    #[test]
    fn whole_images_and_rectangles_keep_their_texels_and_the_ones_around() {
        let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
        // One R8 row is 8 bytes of a 16-byte stride.
        for (format, texel) in [(format::R8, 1), (format::RG8, 2), (format::BGRA8, 4), (format::RGBA16F, 8), (format::RGBA32F, 16)] {
            let mut rig = Rig::new();
            let app = rig.app;
            for id in [A, B] { rig.image(app, id, format); }
            let from = pattern(texel);
            rig.upload(app, A, [0, 0, 8, 4], &from);
            let mut into = vec![0xee; from.len()];
            rig.upload(app, B, [0, 0, 8, 4], &into);
            for p in [part([5, 1], [1, 2], [3, 2]), part([0, 0], [7, 3], [1, 1]), whole()] {
                into = expected(&from, &into, &p);
                assert!(rig.copy(app, A, B, p));
                rig.settle();
                assert_eq!(rig.texels(app, B), into, "{format} {p:?}");
            }
            assert_eq!(rig.texels(app, A), from);
            // Within one image, side by side and one above the other.
            for p in [part([0, 0], [4, 0], [4, 4]), part([0, 0], [0, 2], [8, 2])] {
                into = expected(&into, &into, &p);
                assert!(rig.copy(app, B, B, p));
                rig.settle();
                assert_eq!(rig.texels(app, B), into, "{format} {p:?}");
            }
            rig.end();
        }
    }

    #[test]
    fn what_an_image_does_not_have_is_refused() {
        let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
        let mut rig = Rig::new();
        let app = rig.app;
        let [bgra, depth, stencil] = [4, 5, 6].map(|i| Id::new(i, 1));
        for (id, format) in [(A, format::RGBA8), (B, format::RGBA8), (bgra, format::BGRA8), (depth, format::DEPTH32F),
            (stencil, format::DEPTH24_STENCIL8)] { rig.image(app, id, format); }
        let w = whole();
        for p in [
            TextureCopyParams { src_mip: 1, ..w }, TextureCopyParams { dst_mip: 1, ..w },
            TextureCopyParams { src_layer: 1, ..w }, TextureCopyParams { dst_layer: 1, ..w },
            TextureCopyParams { src_origin: [0, 0, 1], ..w }, TextureCopyParams { dst_origin: [0, 0, 1], ..w },
            TextureCopyParams { extent: [8, 4, 0], ..w }, TextureCopyParams { extent: [8, 4, 2], ..w },
            part([0, 0], [0, 0], [0, 4]), part([0, 0], [0, 0], [8, 0]),
            part([1, 0], [0, 0], [8, 4]), part([0, 1], [0, 0], [8, 4]), part([0, 0], [1, 0], [8, 4]), part([0, 0], [0, 1], [8, 4]),
            part([u32::MAX, 0], [0, 0], [2, 1]), part([0, 0], [0, u32::MAX], [1, 2]),
        ] { assert!(!rig.copy(app, A, B, p), "{p:?}"); }
        for (src, dst) in [(A, bgra), (bgra, A), (depth, depth), (depth, A), (A, depth), (stencil, stencil)] {
            assert!(!rig.copy(app, src, dst, part([0, 0], [4, 0], [4, 4])), "{src:?} to {dst:?}");
        }
        let s = rig.world.session_mut(app).unwrap();
        rig.core.texture_copy(s, A, Id::new(9, 1), &w);
        assert_eq!((s.stats.stale_ids, rig.core.commands.is_empty()), (1, true));
        assert!(rig.copy(app, A, B, w));
        rig.settle();
        rig.end();
    }

    #[test]
    fn rectangles_that_share_memory_are_refused_through_an_import_too() {
        let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
        let mut rig = Rig::new();
        let (desktop, app) = (rig.desktop, rig.app);
        rig.image(desktop, A, format::RGBA8);
        for id in [B, C] { rig.import((desktop, A), (app, id)); }
        assert_ne!(rig.texture(app, B).range.va, rig.texture(app, C).range.va);
        let from = pattern(4);
        rig.upload(desktop, A, [0, 0, 8, 4], &from);
        for (sid, src, dst) in [(desktop, A, A), (app, B, B), (app, B, C)] {
            for p in [whole(), part([0, 0], [3, 0], [4, 4]), part([0, 2], [0, 1], [8, 2]), part([2, 2], [1, 1], [2, 2])] {
                assert!(!rig.copy(sid, src, dst, p), "{p:?}");
            }
        }
        let p = part([0, 0], [4, 1], [4, 3]);
        assert!(rig.copy(app, B, C, p));
        rig.settle();
        assert_eq!(rig.texels(desktop, A), expected(&from, &from, &p));
        rig.end();
    }

    #[test]
    fn a_copy_waits_for_the_passes_before_it_and_later_work_of_both_queues_waits_for_it() {
        let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
        let mut rig = Rig::new();
        let (desktop, app) = (rig.desktop, rig.app);
        for id in [A, B, C] { rig.image(desktop, id, format::RGBA8); }
        for id in [A, B] { rig.import((desktop, id), (app, id)); }
        rig.image(app, C, format::RGBA8);
        let (from, old) = (pattern(4), vec![0xee; 128]);
        rig.upload(desktop, A, [0, 0, 8, 4], &from);
        rig.upload(desktop, B, [0, 0, 8, 4], &old);

        // A pass in flight draws the source. Uploads to both ends and a pass that samples the
        // destination come later, from the other queue.
        rig.pass(desktop, &[], A);
        assert!(rig.copy(desktop, A, B, whole()));
        rig.upload(app, A, [0, 0, 1, 1], &[7; 4]);
        rig.upload(app, B, [1, 0, 1, 1], &[8; 4]);
        rig.pass(app, &[B], C);
        rig.settle();
        assert_eq!((rig.peer.kicks(), rig.texels(desktop, A), rig.texels(desktop, B)), (1, from.clone(), old));
        rig.retire(1);
        let mut copied = from.clone();
        copied[4..8].fill(8);
        assert_eq!((rig.peer.kicks(), rig.texels(desktop, B)), (2, copied.clone()), "the copy, then the upload over it");
        assert_eq!(rig.texels(desktop, A)[..4], [7; 4]);

        // That pass still samples the destination: a copy into it waits, one out of it does not.
        assert!(rig.copy(desktop, B, C, whole()));
        assert!(rig.copy(desktop, A, B, whole()));
        rig.settle();
        assert_eq!((rig.texels(desktop, C), rig.texels(desktop, B)), (copied.clone(), copied));
        rig.retire(2);
        assert_eq!(rig.texels(desktop, B), rig.texels(desktop, A));
        rig.end();
    }

    #[test]
    fn a_copy_waits_for_a_pass_the_other_queue_has_not_published() {
        let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
        for drawn_into in [A, B] {
            let mut rig = Rig::new();
            let (desktop, app) = (rig.desktop, rig.app);
            for id in [A, B, C] { rig.image(desktop, id, format::RGBA8); }
            rig.import((desktop, drawn_into), (app, A));
            for id in [B, C] { rig.image(app, id, format::RGBA8); }
            rig.upload(desktop, A, [0, 0, 8, 4], &pattern(4));
            // The app's upload waits for its first pass, and its second pass behind that.
            rig.pass(app, &[B], C);
            rig.settle();
            rig.upload(app, B, [0, 0, 1, 1], &[7; 4]);
            rig.pass(app, &[], A);
            assert!(rig.copy(desktop, A, B, whole()));
            for n in [1, 2] {
                rig.settle();
                assert_eq!(rig.peer.kicks(), n);
                assert_ne!(rig.texels(desktop, B), pattern(4), "before pass {n} retired");
                rig.retire(n);
            }
            assert_eq!(rig.texels(desktop, B), pattern(4));
            rig.end();
        }
    }

    #[test]
    fn a_desktop_upload_does_not_overtake_an_apps_copy() {
        let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
        let mut rig = Rig::new();
        let (desktop, app) = (rig.desktop, rig.app);
        for id in [A, B] {
            rig.image(desktop, id, format::RGBA8);
            rig.import((desktop, id), (app, id));
        }
        rig.upload(desktop, A, [0, 0, 8, 4], &pattern(4));
        rig.pass(app, &[], A);
        assert!(rig.copy(app, A, B, whole()));
        // The desktop's queue goes first, and nothing in flight touches the destination.
        rig.upload(desktop, B, [0, 0, 1, 1], &[7; 4]);
        rig.settle();
        assert_ne!(rig.texels(desktop, B)[..4], [7; 4]);
        rig.retire(1);
        let texels = rig.texels(desktop, B);
        assert_eq!((&texels[..4], &texels[4..]), (&[7; 4][..], &pattern(4)[4..]));
        rig.end();
    }

    #[test]
    fn nothing_overtakes_a_pass_the_other_queue_has_not_published() {
        let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
        for later in ["samples it", "draws into it", "uploads to it", "reads it back"] {
            let mut rig = Rig::new();
            let (desktop, app) = (rig.desktop, rig.app);
            for id in [A, B] { rig.image(desktop, id, format::RGBA8); }
            rig.import((desktop, A), (app, A));
            for id in [B, C] { rig.image(app, id, format::RGBA8); }
            rig.upload(desktop, A, [0, 0, 8, 4], &pattern(4));
            rig.unpublished_pass(1, B, C, A);
            let gpu = match later {
                "samples it" => { rig.pass(desktop, &[A], B); true }
                "draws into it" => { rig.pass(desktop, &[], A); true }
                "uploads to it" => { rig.upload(desktop, A, [0, 0, 1, 1], &[7; 4]); false }
                _ => { rig.read(desktop, A); false }
            };
            rig.settle();
            let landed = |rig: &mut Rig| rig.texels(desktop, A)[..4] == [7; 4] || !rig.answers().is_empty();
            assert!(rig.peer.kicks() == 1 && !landed(&mut rig), "{later}");
            // The pass goes first. One after it follows at once, for the GPU orders the two. The CPU
            // waits until it retired.
            rig.retire(1);
            assert!(rig.peer.kicks() == 2 + u32::from(gpu) && !landed(&mut rig), "{later}");
            rig.retire(2);
            assert_eq!(landed(&mut rig), !gpu, "{later}");
            if gpu { rig.retire(3); }
            assert!(rig.core.commands.is_empty() && !rig.core.hazards.values().any(Hazard::queued), "{later}");
            rig.end();
        }
    }

    #[test]
    fn queues_that_wait_on_each_other_in_turn_never_stall() {
        let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
        let mut rig = Rig::new();
        let sessions = [rig.desktop, rig.app];
        for id in [A, B, C] {
            rig.image(sessions[0], id, format::RGBA8);
            rig.import((sessions[0], id), (sessions[1], id));
        }
        // Every command reads or writes what the other queue's last ones did.
        for i in 0..60 {
            let (sid, ids) = (sessions[i % 2], [A, B, C]);
            let [from, to] = [ids[i % 3], ids[(i + 1 + i / 6 % 2) % 3]];
            match i % 7 {
                0 | 3 => rig.pass(sid, &[from], to),
                1 => assert!(rig.copy(sid, from, to, whole())),
                2 | 5 => rig.upload(sid, to, [0, 0, 1, 1], &[i as u8; 4]),
                4 => rig.pass(sid, &[to], to),
                _ => rig.read(sid, from),
            }
        }
        rig.settle();
        let mut retired = 0;
        while !rig.core.commands.is_empty() {
            assert!(rig.peer.kicks() > retired, "{} commands wait and nothing is in flight", rig.core.commands.desktop.len() + rig.core.commands.apps.len());
            retired += 1;
            rig.retire(retired);
        }
        assert_eq!((rig.answers().len(), rig.core.hazards.values().any(Hazard::queued)), (8, false));
        while retired < rig.peer.kicks() { retired += 1; rig.retire(retired); }
        rig.end();
    }

    #[test]
    fn a_readback_has_the_writes_before_it_and_none_after() {
        let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
        for copied in [false, true] {
            let mut rig = Rig::new();
            let (desktop, app) = (rig.desktop, rig.app);
            rig.image(desktop, A, format::RGBA8);
            rig.import((desktop, A), (app, A));
            for id in [B, C] { rig.image(app, id, format::RGBA8); }
            // The app's queue waits at its upload to B. What it writes to the shared image is behind that.
            rig.pass(app, &[B], C);
            rig.settle();
            rig.upload(app, B, [0, 0, 8, 4], &pattern(4));
            if copied { assert!(rig.copy(app, B, A, whole())); } else { rig.upload(app, A, [0, 0, 8, 4], &pattern(4)); }
            rig.read(desktop, A);
            rig.settle();
            assert!(rig.answers().is_empty(), "before the write");
            rig.retire(1);
            assert_eq!(rig.answers(), [pattern(4)]);

            // The app reads what its pass drew. The desktop's queue goes first, but its upload waits.
            rig.pass(app, &[], A);
            rig.read(app, A);
            rig.upload(desktop, A, [0, 0, 1, 1], &[7; 4]);
            rig.settle();
            assert!(rig.answers().is_empty(), "before the pass retired");
            rig.retire(2);
            assert_eq!(rig.answers(), [pattern(4)]);
            assert_eq!(rig.texels(desktop, A)[..4], [7; 4]);
            rig.end();
        }
    }

    #[test]
    fn an_image_stays_until_the_readback_before_its_free() {
        let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
        let mut rig = Rig::new();
        let app = rig.app;
        rig.image(app, A, format::RGBA8);
        rig.upload(app, A, [0, 0, 8, 4], &pattern(4));
        let va = rig.texture(app, A).range.va;
        rig.pass(app, &[], A);
        rig.read(app, A);
        // The app gets the display, and its work the other queue.
        rig.core.active_session = Some(app);
        rig.core.texture_destroy(app, A);
        rig.settle();
        assert!(rig.peer.mapped(va) && rig.answers().is_empty());
        rig.retire(1);
        assert_eq!(rig.answers(), [pattern(4)]);
        assert!(!rig.peer.mapped(va) && rig.core.commands.is_empty());
        rig.end();
    }

    #[test]
    fn a_closed_session_holds_back_nobody() {
        let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
        for reads in [false, true] {
            let mut rig = Rig::new();
            let (desktop, app) = (rig.desktop, rig.app);
            rig.image(desktop, A, format::RGBA8);
            rig.import((desktop, A), (app, A));
            for id in [B, C] { rig.image(app, id, format::RGBA8); }
            rig.pass(app, &[B], C);
            rig.settle();
            rig.upload(app, B, [0, 0, 1, 1], &[9; 4]);
            if reads { rig.read(app, A); } else { rig.pass(app, &[], A); }
            rig.upload(desktop, A, [0, 0, 1, 1], &[7; 4]);
            rig.settle();
            assert_ne!(rig.texels(desktop, A)[..4], [7; 4], "reads {reads}");
            rig.core.session_closed(app);
            rig.settle();
            assert_eq!(rig.texels(desktop, A)[..4], [7; 4], "reads {reads}");
            rig.retire(1);
            assert!(rig.core.commands.is_empty() && rig.answers().is_empty());
            rig.end();
        }
    }

    #[test]
    fn a_closed_sessions_images_stay_until_its_copies_ran() {
        let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
        let mut rig = Rig::new();
        let desktop = rig.desktop;
        for id in [A, B] { rig.image(desktop, id, format::RGBA8); }
        let to = rig.texture(desktop, B).range.va;
        rig.pass(desktop, &[], A);
        assert!(rig.copy(desktop, A, B, whole()));
        rig.settle();
        // Its frees go through the apps queue: the display is nobody's now.
        rig.core.session_closed(desktop);
        rig.settle();
        assert!(rig.peer.mapped(to), "freed under a queued copy");
        rig.retire(1);
        assert!(!rig.peer.mapped(to) && rig.core.commands.is_empty());
        rig.end();
    }
}
