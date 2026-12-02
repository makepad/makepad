//! The startup image of a manifest (cache.rs): the code of the slots a program's start installed
//! before its first present, stored once in the manifest entry -- each slot's code as its code
//! entry has it, with its relocations re-expressed against tables of the identities they name
//! (slot keys, symbols, files), each once, and the crates its code is made from with their whole
//! fingerprints. A later run with the same manifest resolves each identity once, places the code
//! of every slot whose crates are unchanged in one block of code memory, links it there in one
//! pass and installs those slots before main (`prelink`), instead of a key, a lookup, a
//! certificate check, a link and an install per slot on its first call. The image is part of
//! the manifest entry, not a store of its own; it is written again with the manifest when it did
//! not prelink whole.
//!
//! The slots the image's keys name are made in one go, in image order, and every key is decoded
//! (`decode_identities`) before any code is linked to its slot: a stored key that does not decode
//! in this run (an edit, a crate's definitions that are not loaded) has no slot, so what names it
//! stays lazy and is built from source, and no code ever reaches a slot without an identity. A
//! lookup by encoded bytes finds an image slot through the image's sorted key index.

use super::*;

type BuiltImage = (Vec<u8>, u32, Vec<u64>);

/// An image build that gave way in record_manifest, kept for the next try of the same build.
#[derive(Default)]
pub(super) struct ImageResume {
    work: Box<ImageWork>,
    /// Phases before this one are done. `at` is the next iteration of the current phase.
    phase: u8,
    at: usize,
    n: u32,
    placed: Vec<u64>,
    /// The four logged milestones and the total active time of earlier tries, in milliseconds.
    ph: [f64; 5],
    /// The requested slots, live-edited crate count and replacement log position at the start.
    ids: Vec<u32>,
    edited: usize,
    replaced_at: usize,
    /// The replacement log position its last try saw, and the slots replaced after it placed them
    /// (their image code is older than their entry: `refresh_resume`)
    replaced_seen: usize,
    stale: Vec<u64>,
    by_bytes_filled: bool,
    /// Chosen before add_called, for its count of transitively added slots.
    initial_chosen: usize,
}

impl Cache {
    /// Build `r` (one that gave way) made current for this try of the build of `ids` (`pend`: this
    /// try's pending code entries by key). Of the slots replaced since its last try, one it placed
    /// holds older code now (stale), and one it chose but has not placed takes its entry again, as
    /// a fresh build would choose it (its code is read when it is placed: the latest). Ok(Some(n)):
    /// it goes on, n slots chosen again; Ok(None): `stop` said yes (what it did holds; the next try
    /// does the rest). Err(why): it starts over -- its slots changed, a live edit, or more than 1%
    /// of its chosen slots hold code replaced after it placed them.
    fn refresh_resume(&mut self, u: &Unit, r: &mut ImageResume, ids: &[u32], edited: usize, pend: &HashMap<u128, usize>, stop: &dyn Fn() -> bool) -> Result<Option<usize>, String> {
        if r.ids != ids { return Err(format!("its slots changed ({} then, {} now)", r.ids.len(), ids.len())); }
        if r.edited != edited { return Err(format!("crates were edited live since ({} then, {} now)", r.edited, edited)); }
        let new = r.replaced_seen.min(self.replaced.len())..self.replaced.len();
        if new.is_empty() { return Ok(Some(0)); }
        let mut again = Vec::new();
        for &id in &self.replaced[new] {
            if has_bit(&r.placed, id) { set_bit(&mut r.stale, id); } else { set_bit(&mut again, id); }
        }
        let stale = r.stale.iter().map(|w| w.count_ones() as usize).sum::<usize>();
        if stale * 100 > r.work.chosen.len() {
            return Err(format!("{} of its {} chosen slots were replaced after it placed them", stale, r.work.chosen.len()));
        }
        let mut n = 0;
        for j in 0..r.work.chosen.len() {
            let id = r.work.chosen[j].0;
            if !has_bit(&again, id) { continue; }
            n += 1;
            if n % 64 == 0 && stop() { return Ok(None); }
            // (no entry now: key 0 names none, so the slot is left out where it is read, as a
            // fresh build would leave it out)
            r.work.chosen[j].1 = self.slot_key(u, id).and_then(|key0| self.image_entry(id, key0, pend)).unwrap_or(0);
        }
        r.replaced_seen = self.replaced.len();
        Ok(Some(n))
    }

    /// (test) Whether the build that gave way placed slot `id` (None: no build gave way).
    #[cfg(test)]
    pub(super) fn image_resume_placed(&self, id: u32) -> Option<bool> {
        self.image_resume.as_ref().map(|r| has_bit(&r.placed, id))
    }

    pub(super) fn discard_image_resume(&mut self) {
        if let Some(resume) = self.image_resume.take() {
            crate::run::drop_later(Box::new(resume));
        }
    }

    /// The prelinked startup image of slots `ids` (the manifest's slots before the first present):
    /// each slot's code as its code entry has it -- the entry the next run's lookup would link
    /// (`image_payload`) -- with its relocations re-expressed against tables of the identities
    /// they name (slot keys, symbols, files: each once), and the crates its code is made from
    /// (the crates its key names and those of its dependency certificate) with their whole
    /// fingerprints now. A slot whose entry cannot be read here is left out (it links lazily).
    /// With the image, the slots it holds.
    /// Err: `stop` said yes; the caller drops the manifest for now. It is asked often enough that
    /// no step holds the owner for more than a few ms between two asks (a refresh in the session
    /// runs while the UI thread reaches new code: each of its first calls waits for the owner).
    /// The image's bytes, its slots, and its slots as a bit per slot id (what counts as its own
    /// when code is replaced later: image_replaced), with the replacement log position it began at.
    pub(super) fn build_image(&mut self, u: &Unit, ids: &[u32], stop: &dyn Fn() -> bool) -> Result<(Option<BuiltImage>, usize), ()> {
        let edited = crate::reload::edited_crates().len();
        let mut pending = ImagePending::default();
        let start = std::time::Instant::now();
        // A spill between attempts can move all of the pending entries into stores.
        crate::run::yield_section("image chosen");
        if self.index_pending(KIND_CODE, &mut pending.code, stop).is_err() {
            crate::run::drop_later(Box::new(pending));
            return Err(());
        }
        let fresh = ImageResume { ids: ids.to_vec(), edited, replaced_at: self.replaced.len(), replaced_seen: self.replaced.len(), ..Default::default() };
        let mut resume = match self.image_resume.take() {
            None => fresh,
            Some(mut r) => match self.refresh_resume(u, &mut r, ids, edited, &pending.code, stop) {
                Ok(Some(again)) => {
                    if self.verbose {
                        eprintln!("relax cache: startup image build resumed in phase {} at {} ({:.1} ms of earlier tries; {} replaced slots it had not placed chosen again)", r.phase, r.at, r.ph[4], again);
                    }
                    r
                }
                Ok(None) => {
                    r.ph[4] += start.elapsed().as_secs_f64() * 1e3;
                    self.image_resume = Some(r);
                    crate::run::drop_later(Box::new(pending));
                    return Err(());
                }
                Err(why) => {
                    if self.verbose { eprintln!("relax cache: startup image build that gave way starts over: {why}"); }
                    #[cfg(test)]
                    { self.image_starts_over += 1; }
                    crate::run::drop_later(Box::new(r));
                    fresh
                }
            },
        };
        match self.build_image_in(u, &mut resume, &mut pending, stop, start) {
            Ok(img) => {
                let at = resume.replaced_at;
                // A large build has ~600,000 allocations. The writer frees them off the owner.
                crate::run::drop_later(Box::new((resume, pending)));
                Ok((img, at))
            }
            Err(()) => {
                crate::run::drop_later(Box::new(pending));
                resume.ph[4] += start.elapsed().as_secs_f64() * 1e3;
                self.image_resume = Some(resume);
                Err(())
            }
        }
    }

    fn build_image_in(&mut self, u: &Unit, resume: &mut ImageResume, pending: &mut ImagePending, stop: &dyn Fn() -> bool, start: std::time::Instant) -> Result<Option<BuiltImage>, ()> {
        let elapsed_before = resume.ph[4];
        let elapsed = || elapsed_before + start.elapsed().as_secs_f64() * 1e3;
        // (`pending.code` is this try's: build_image)
        let ImagePending { code: pend, data: pend_data, constants: pend_const } = pending;
        if resume.phase == 0 {
            let chosen = &mut resume.work.chosen;
            chosen.reserve(resume.ids.len() - resume.at);
            for (i, &id) in resume.ids.iter().enumerate().skip(resume.at) {
                if i % 8 == 7 && stop() { resume.at = i; return Err(()); }
                // interpreted slots link one by one (their code is not machine code to place); so do
                // sandboxed twins (the image prelinks before any sandbox is set up: not_in_image)
                if relax_codegen::interp::is_entry(u.fns[id as usize].code) || not_in_image(u, id) { continue; }
                if let Some((k, crates)) = self.image_slot_entry(u, id, pend) {
                    chosen.push((id, k, crates));
                }
            }
            resume.initial_chosen = chosen.len();
            resume.phase = 1;
            resume.at = 0;
        }
        if resume.phase == 1 {
            // the fns the chosen code calls (directly, transitively) that ran this session -- as their
            // own code, or inlined into code -- with a code entry: the image places them too. Startup
            // code a later tier replaced (O2/O3 over the O1 code that inlined them) calls them as fns
            // of their own; without them in the image every such call was a lazy link on the thread
            // that made it, the UI thread's first frames after the present (a large app: ~200 back to back
            // on the first warm start after a cold one, 50-90 ms: the JIT indicator).
            crate::run::yield_section("image add_called");
            self.add_called(u, resume, pend, stop)?;
            resume.phase = 2;
            resume.at = 0;
        }
        let ImageWork { chosen, in_image, tab, slots, blob, data, thunk_keys, key_crates, .. } = &mut *resume.work;
        let twinlink = !relax_backend::stats::opt_off(&u.prog.session.options, "-twinlink");
        if resume.phase == 2 {
            // SPEC-V: the image sends a verified-clean caller's calls to a twin to the twin's base when the
            // base's code is in the image too (a twin's key is its base's key behind tag 4): the code is
            // the caller's earlier (unverified) lowering, sound to call verified code once the caller's
            // own verdict is clean and asks for no run-time disjoint-index checks, and never from a twin
            // (Unit::twin_caller_kept). Later warm launches then never run the cold launch's twins (the race's
            // draw path: draw_view .. set_uniform), at no link cost (twin_link_target for the lazy path).
            crate::run::yield_section("image twins");
            if stop() { return Err(()); }
            if twinlink {
                for (i, (id, _, _)) in chosen.iter().enumerate().skip(resume.at) {
                    if i % 256 == 255 && stop() { resume.at = i; return Err(()); }
                    if let Some(b) = self.slot_bytes_known(*id) { in_image.insert(b); }
                }
            }
            resume.phase = 3;
            resume.at = 0;
        }
        if resume.phase == 3 {
            crate::run::yield_section("image twins");
            if stop() { return Err(()); }
            // ... or when the base has a code entry outside the image (stored, or written this run):
            // the next run's first call links it lazily, as it would the twin's. A hot twin's base
            // never ran (nothing called it: the callers are this image's), so it is never among the
            // slots before the first present; twin_base_build gives it the entry in the background.
            // Without this every warm launch ran the race's draw twins and built them at O3 again.
            if twinlink {
                for t in resume.at..u.fns.len() {
                    if t % 16 == 15 && stop() { resume.at = t; return Err(()); }
                    let crate::jit::FnKey::Plain(b) = u.fns[t].key else { continue };
                    if (b as usize) >= u.fns.len() || matches!(u.verdict_state(b), crate::jit::Verdict::Failed(_)) { continue; }
                    let Some(k) = self.slot_key(u, b) else { continue };
                    if self.entry_tier(k).is_none() && !pend.contains_key(&k) { continue; }
                    if let Some(bytes) = self.slot_bytes_known(b) {
                        in_image.insert(bytes);
                    }
                }
            }
            resume.phase = 4;
            resume.at = 0;
        }
        if resume.phase == 4 {
            crate::run::yield_section("image slots");
            for (i, (id, k, crates)) in chosen.iter().enumerate().skip(resume.at) {
                if i % 16 == 15 && stop() { resume.at = i; return Err(()); }
                let Some(payload) = self.image_payload(*k, pend) else { continue };
                // which payload of the key the image's code is (a stored one's checksum is the
                // index's, which image_payload checked it against)
                let sum = if pend.contains_key(k) { crate::store::stored_sum(KIND_CODE, &payload) } else { let Some(s) = self.entry_sum(*k) else { continue }; s };
                let Some(bytes) = self.slot_bytes_known(*id) else { continue };
                let mut cr: Vec<u32> = crates.clone();
                // (a twin call kept counts the first failing clause: crate::jit::twin_kept_summary)
                let caller_kept = if twinlink { u.twin_caller_kept(*id) } else { Some(crate::jit::TwinKept::Off) };
                let retarget = |t: &[u8]| -> bool {
                    if t.first().copied().and_then(KeyKind::of) != Some(KeyKind::Twin) { return false; }
                    let why = caller_kept.or_else(|| (!in_image.contains(&t[1..])).then_some(crate::jit::TwinKept::BaseNoCode));
                    if let Some(why) = why { crate::jit::TWIN_KEPT[1][why as usize].fetch_add(1, std::sync::atomic::Ordering::Relaxed); }
                    why.is_none()
                };
                if image_slot(tab, slots, blob, *k, sum, bytes, &payload, &mut cr, &self.crate_by_ident, &retarget).is_some() {
                    resume.n += 1;
                    set_bit(&mut resume.placed, *id);
                }
            }
            resume.ph[0] = elapsed();
            if resume.n == 0 {
                return Ok(None);
            }
            resume.phase = 5;
            resume.at = 0;
        }
        // the data objects the symbols name (tag 2), and the ones those name in turn: the
        // prelink places them as one block (place_data) instead of a link_data per object
        crate::run::yield_section("image data pending");
        self.index_pending(KIND_DATA, pend_data, stop)?;
        self.index_pending(KIND_CONST, pend_const, stop)?;
        if resume.phase == 5 {
            // the definition maps the static symbols' decodes need (static_value_obj), built first
            // in steps: a large crate's map, built at its first decode, held the owner 10-35 ms in
            // one step of the loop below
            if self.mapped_definitions.is_none() {
                crate::run::yield_section("image def maps");
                // (a byte and a hash lookup per symbol: no yield check; the maps it finds missing
                // are built in checked steps below)
                let mut crates: Vec<u32> = Vec::new();
                for b in tab.syms.list.iter().skip(resume.at) {
                    // (the definition's crate: after the tag, and a thread-local's shape byte)
                    let at = match b.first() { Some(&3) => 1, Some(&11) => 2, _ => continue };
                    if b.len() < at + 16 { continue; }
                    let ci = u128::from_le_bytes(b[at..at + 16].try_into().unwrap());
                    if let Some(&c) = self.crate_by_ident.get(&ci) {
                        if !self.def_maps.contains_key(&c) && !crates.contains(&c) { crates.push(c); }
                    }
                }
                let t = std::time::Instant::now();
                for &c in &crates {
                    if self.map_crate_defs(u, c, stop) == Ok(false) { return Err(()); }
                }
                if self.verbose && !crates.is_empty() {
                    eprintln!("relax cache: startup image: definition maps of {} crates built ahead of their static symbols in {:.1} ms", crates.len(), t.elapsed().as_secs_f64() * 1e3);
                }
            }
            crate::run::yield_section("image data symbols");
            let mut i = resume.at;
            // Each indexed object has either been processed or is still on the queue.
            let mut steps = i + (data.objs.len() - data.queue.len());
            let mut check = || { steps += 1; steps % 8 == 0 && stop() };
            loop {
                while !data.queue.is_empty() {
                    if check() { resume.at = i; return Err(()); }
                    let o = data.queue.pop().unwrap();
                    self.image_data_obj(tab, data, o as usize, pend_data);
                }
                if i == tab.syms.list.len() { break; }
                if check() { resume.at = i; return Err(()); }
                let b = &tab.syms.list[i];
                if b.first() == Some(&2) && b.len() >= 17 {
                    let k = u128::from_le_bytes(b[1..17].try_into().unwrap());
                    let o = data.index(k);
                    data.sym.push((i as u32, o));
                } else if is_static_sym(b) {
                    // a static or a thread-local's: its cached initial value (const_value's
                    // object) goes with the data
                    let b = b.clone();
                    if let Some(o) = self.static_value_obj(u, &b, data, pend_const) {
                        data.statics.push((i as u32, o));
                    }
                }
                i += 1;
            }
            resume.phase = 6;
            resume.at = 0;
        }
        if resume.phase == 6 {
            crate::run::yield_section("image data settle");
            data.settle(stop).ok_or(())?;
            resume.ph[1] = elapsed();
            resume.phase = 7;
            resume.at = 0;
        }
        if resume.phase == 7 {
            if stop() { return Err(()); }
            // the functions thunk symbols name (fn pointers in data: vtables, callbacks) are keys
            // too: the prelink makes their slots with the others, so linking a thunk is a lookup by
            // bytes instead of a fn key decode per symbol (a large app: ~18k of 22k thunks)
            crate::run::yield_section("image thunks");
            for i in resume.at..tab.syms.list.len() {
                if i % 1024 == 1023 && stop() { resume.at = i; return Err(()); }
                let b = &tab.syms.list[i];
                if b.first() == Some(&7) && b.len() > 9 {
                    let key = b[1..b.len() - 8].to_vec();
                    thunk_keys.push(tab.keys.id(&key));
                }
            }
            thunk_keys.sort_unstable();
            thunk_keys.dedup();
            resume.phase = 8;
            resume.at = 0;
        }
        if resume.phase == 8 {
            // per key, the crates it names: a later run decodes a key that names a crate changed
            // since (or one not known here) before it links any slot to it (`prelink`)
            crate::run::yield_section("image key crates");
            key_crates.reserve(tab.keys.list.len() - resume.at);
            for k in resume.at..tab.keys.list.len() {
                if k % 256 == 255 && stop() { resume.at = k; return Err(()); }
                let b = std::mem::take(&mut tab.keys.list[k]);
                key_crates.push(self.key_crates(u, &b));
                tab.keys.list[k] = b;
            }
            resume.ph[2] = elapsed();
            if stop() { resume.at = tab.keys.list.len(); return Err(()); }
            for c in key_crates.iter().flatten().flatten() {
                let next = tab.crates.len() as u32;
                if *tab.crate_at.entry(*c).or_insert(next) == next {
                    tab.crates.push(*c);
                }
            }
            resume.phase = 9;
            resume.at = 0;
        }
        crate::run::yield_section("image encode");
        let mut e = E::default();
        // its whole size at once, exactly (each part as it is written below): growing it past the
        // tables to the code copied last moved tens of MB in one step between two yield checks
        let size = 4 + tab.crates.len() * 32
            + [&tab.keys, &tab.syms, &tab.files].iter().map(|t| 4 + t.list.iter().map(|b| 4 + b.len()).sum::<usize>()).sum::<usize>()
            + 4 + tab.keys.list.len() * 4
            + 4 + thunk_keys.len() * 4
            + key_crates.iter().map(|kc| 4 + kc.as_ref().map_or(0, |cs| cs.len() * 4)).sum::<usize>()
            + data.encoded_len()
            + 4 + slots.0.len() + 4 + blob.len();
        e.0.reserve_exact(size);
        e.u32(tab.crates.len() as u32);
        for &c in &tab.crates {
            e.u128(self.crate_ident[c as usize]);
            e.u128(self.fp_now(c as usize).unwrap_or(0));
        }
        for t in [&tab.keys, &tab.syms, &tab.files] {
            e.u32(t.list.len() as u32);
            for (i, b) in t.list.iter().enumerate() {
                if i % 1024 == 1023 && stop() { return Err(()); }
                e.bytes(b);
            }
        }
        if stop() { return Err(()); }
        // the keys' indices in the order of their bytes: a lookup by bytes is a binary search
        // (sorted in runs of 4096 keys, merged pairwise: a yield check between the steps)
        let mut sorted: Vec<u32> = (0..tab.keys.list.len() as u32).collect();
        let by_bytes = |a: &u32, b: &u32| tab.keys.list[*a as usize].cmp(&tab.keys.list[*b as usize]);
        for run in sorted.chunks_mut(4096) {
            run.sort_unstable_by(by_bytes);
            if stop() { return Err(()); }
        }
        let mut width = 4096;
        while width < sorted.len() {
            let mut merged = Vec::with_capacity(sorted.len());
            for pair in sorted.chunks(2 * width) {
                let (a, b) = pair.split_at(width.min(pair.len()));
                let (mut i, mut j) = (0, 0);
                while i < a.len() && j < b.len() {
                    // (the last passes merge one or two pairs of the whole list: asked inside too)
                    if (i + j) % 4096 == 4095 && stop() { return Err(()); }
                    if by_bytes(&b[j], &a[i]) == std::cmp::Ordering::Less { merged.push(b[j]); j += 1; } else { merged.push(a[i]); i += 1; }
                }
                merged.extend_from_slice(&a[i..]);
                merged.extend_from_slice(&b[j..]);
                if stop() { return Err(()); }
            }
            sorted = merged;
            width *= 2;
        }
        e.u32(sorted.len() as u32);
        for k in sorted {
            e.u32(k);
        }
        e.u32(thunk_keys.len() as u32);
        for &k in thunk_keys.iter() {
            e.u32(k);
        }
        for (i, kc) in key_crates.iter().enumerate() {
            if i % 1024 == 1023 && stop() { return Err(()); }
            match kc {
                Some(cs) => {
                    e.u32(cs.len() as u32);
                    for c in cs {
                        e.u32(tab.crate_at[c]);
                    }
                }
                None => e.u32(u32::MAX),
            }
        }
        if stop() { return Err(()); }
        crate::run::yield_section("image data encode");
        if data.encode(&mut e, stop).is_none() { return Err(()); }
        resume.ph[3] = elapsed();
        crate::run::yield_section("image copy");
        e.u32(resume.n);
        for part in slots.0.chunks(1 << 20) {
            e.0.extend_from_slice(part);
            if stop() { return Err(()); }
        }
        e.u32(blob.len() as u32);
        for part in blob.chunks(1 << 20) {
            e.0.extend_from_slice(part);
            if stop() { return Err(()); }
        }
        if self.verbose {
            eprintln!("relax cache: startup image of {} slots ({} keys, {} symbols, {} crates, {} KB code); ms: slots to {:.1}, data to {:.1}, key crates to {:.1}, encoded {:.1}; {} bytes written, {} reserved, capacity {}", resume.n, tab.keys.list.len(), tab.syms.list.len(), tab.crates.len(), blob.len() / 1024, resume.ph[0], resume.ph[1], resume.ph[2], resume.ph[3], e.0.len(), size, e.0.capacity());
        }
        Ok(Some((e.0, resume.n, std::mem::take(&mut resume.placed))))
    }

    /// The loaded image's slots, a bit per slot id (the first ask makes it: a replacement's
    /// record, or a mid-run write's refresh check).
    pub(super) fn loaded_bits(&self) -> &[u64] {
        self.loaded_bits.get_or_init(|| {
            let mut bits = Vec::new();
            for &s in self.image_ids.as_ref().map_or(&[][..], |ids| &ids.slot[..]) {
                if s != NO_SLOT { set_bit(&mut bits, s); }
            }
            bits
        })
    }

    /// The crates (of this run) image key `b` names: the crates of the definitions it names and
    /// of the files whose closures it names. None: one of them is not known here.
    pub(super) fn key_crates(&mut self, u: &Unit, b: &[u8]) -> Option<Vec<u32>> {
        let mut atoms = Vec::new();
        skip_fnkey(&mut D { b, p: 0 }, 0, &mut |a| atoms.push(a))?;
        let mut out = Vec::with_capacity(atoms.len());
        for a in atoms {
            out.push(match a {
                Atom::Crate(ident) => *self.crate_by_ident.get(&ident)?,
                Atom::File(ident) => {
                    let f = self.file_by_ident(u, ident)?;
                    *u.prog.file_crate.get(f as usize)?
                }
            });
        }
        out.sort_unstable();
        out.dedup();
        Some(out)
    }

    /// The data object of the cached initial value of the static image symbol `b` names (tag 3:
    /// its definition; tag 11: the shape byte, then its definition), if the cache has one.
    fn static_value_obj(&mut self, u: &Unit, b: &[u8], data: &mut ImageData, pend: &HashMap<u128, usize>) -> Option<u32> {
        let def = self.dec_def(u, &mut D { b, p: if b.first() == Some(&11) { 2 } else { 1 } })?;
        let (key, _, _) = self.const_key(u, def, &[])?;
        // (only a value this run certified: a stored one that no longer holds stays out)
        if !self.const_live.contains(&key) { return None; }
        let payload = match pend.get(&key) {
            Some(&i) => Payload::Mapped(&self.pending[i].1.payload),
            None => match self.get(key) {
                Some((KIND_CONST, p)) => p,
                _ => return None,
            },
        };
        // (the data key ends the payload, after the certificate)
        let dk = u128::from_le_bytes(payload.get(payload.len().checked_sub(16)?..)?.try_into().ok()?);
        Some(data.index(dk))
    }

    /// Data object `o` of `data` (its key known): its record from its data entry (recorded this
    /// run, or in the index); the objects it points to are queued.
    fn image_data_obj(&self, tab: &mut ImageTables, data: &mut ImageData, o: usize, pend: &HashMap<u128, usize>) {
        let key = data.objs[o].key;
        let payload = match pend.get(&key) {
            Some(&i) => Some(Payload::Mapped(&self.pending[i].1.payload)),
            // (checksummed: a corrupt stored entry must not enter a fresh image's checksum)
            None => match self.image_get_checked(key) {
                Some((KIND_DATA, p)) => Some(p),
                _ => None,
            },
        };
        let rec = payload.and_then(|p| (|| {
            let mut d = D { b: &p, p: 0 };
            if d.u32()? != ENTRY_VERSION {
                return None;
            }
            let align = d.u64()?;
            let name = match d.u8()? {
                0 => None,
                1 => Some(d.bytes()?.to_vec()),
                _ => return None,
            };
            let bytes = d.bytes()?;
            let n = d.u32()? as usize;
            let mut rel = Vec::with_capacity(n);
            let mut end = 0;
            for _ in 0..n {
                let off = d.u32()?;
                let at = off as usize;
                if at < end || at.checked_add(8)? > bytes.len() {
                    return None;
                }
                end = at + 8;
                if d.b.get(d.p) == Some(&2) {
                    d.u8()?;
                    let k = d.u128()?;
                    let add = d.u64()?;
                    rel.push((off, DATA_OBJ, data.index(k), add));
                } else {
                    rel.push((off, DATA_SYM, tab.sym(&mut d)?, 0));
                }
            }
            (d.p == p.len()).then(|| (align, name, bytes.to_vec(), rel))
        })());
        let r = &mut data.objs[o];
        if let Some((align, name, bytes, rel)) = rec {
            r.ok = true;
            r.align = align;
            r.name = name;
            r.bytes = bytes;
            r.rel = rel;
        }
    }

    /// Slot `id` was one of the slots the loaded manifest's run installed before its first present
    /// (its identity is in the manifest's startup part): an earlier run called it then.
    pub(crate) fn was_startup_slot(&self, id: u32) -> bool {
        let set = self.startup_ids.get_or_init(|| self.manifest[..self.manifest_present.min(self.manifest.len())].iter().map(|b| identity_hash(b)).collect());
        self.slot_bytes_known(id).is_some_and(|b| set.contains(&identity_hash(&b)))
    }

    /// Slot `id`'s encoded key, already computed (memo of `slot_bytes`), or the key the prelink
    /// made it from.
    fn slot_bytes_known(&self, id: u32) -> Option<Vec<u8>> {
        self.fnkey_bytes.get(&id).cloned().flatten().or_else(|| Some(self.image_ids.as_ref()?.bytes_of(id)?.to_vec()))
    }

    /// The code entry a later run's lookup takes for slot `id` (its key `key0`), from what this
    /// run knows to be valid: the entry recorded now, the entry the slot was linked from, or an
    /// indexed entry whose certificate holds on its crates' fingerprints alone. (An entry counts
    /// as valid when this run recorded it, linked it, or its certificate's fast path holds.)
    fn image_entry(&self, id: u32, key0: u128, pend: &HashMap<u128, usize>) -> Option<u128> {
        let linked = self.linked_key.get(&id).copied();
        let valid = |k: u128| -> bool {
            let Some(p) = self.image_payload(k, pend) else { return false };
            !self.cert_rejected.contains(&k) && (pend.contains_key(&k) || linked == Some(k) || self.cert_fast_path(&p))
        };
        if let Some(k) = linked.filter(|&k| valid(k)) {
            return Some(k);
        }
        valid(key0).then_some(key0)
    }

    /// The manifest records the physical checksum of the entry it copied. If that entry
    /// is still indexed, its tier is already in the manifest. Only replacements need a
    /// tier probe. The code used here comes from the independently checked manifest.
    pub(super) fn image_tier_current(&self, key: u128, sum: u64, tier: u8) -> bool {
        let Some((p, e)) = self.index_at(key) else { return false };
        let store = &self.stores[p as usize];
        let Some(ix) = store.index.get(e as usize) else { return false };
        if ix.key != key || ix.logical_kind() != KIND_CODE || ix.len == 0 { return false; }
        ix.sum == sum || super::stored_tier(store, e as usize, key)
            .is_some_and(|current| super::tier_rank(current) <= super::tier_rank(tier))
    }

    /// At exit an unkeyed slot may still use the verified entry it was prelinked from, with
    /// all the crate dependencies against which that entry was checked.
    fn image_slot_entry(&mut self, u: &Unit, id: u32, pend: &HashMap<u128, usize>) -> Option<(u128, Vec<u32>)> {
        if let Some(key) = self.slot_key(u, id) {
            let entry = self.image_entry(id, key, pend)?;
            return Some((entry, self.slot_crates.get(&id).cloned().unwrap_or_default()));
        }
        if crate::preempt::is_stopped() && self.keys_moved == 0 && self.layout_edited.is_empty() {
            let key = *self.linked_key.get(&id)?;
            let crates = self.linked_crates.get(&id)?;
            return self.image_entry(id, key, pend).map(|entry| (entry, crates.clone()));
        }
        None
    }

    /// build_image: appends to `chosen` the slots its code calls (call and slot-word relocations,
    /// transitively) that were called this session and have an image entry.
    fn add_called(&mut self, u: &Unit, resume: &mut ImageResume, pend: &HashMap<u128, usize>, stop: &dyn Fn() -> bool) -> Result<(), ()> {
        let ImageWork { chosen, by_bytes, .. } = &mut *resume.work;
        if !resume.by_bytes_filled {
            by_bytes.reserve(self.fnkey_bytes.len().saturating_sub(by_bytes.len()));
            for (n, (&id, b)) in self.fnkey_bytes.iter().enumerate() {
                if n % 1024 == 1023 && stop() { return Err(()); }
                if let Some(b) = b { by_bytes.insert(b.clone(), id); }
            }
            if let Some(ids) = self.image_ids.as_ref() {
                for id in ids.first..ids.first + ids.pending.len() as u32 {
                    if id % 1024 == 1023 && stop() { return Err(()); }
                    if let Some(b) = ids.bytes_of(id) { by_bytes.entry(b.to_vec()).or_insert(id); }
                }
            }
            resume.by_bytes_filled = true;
        }
        if stop() { return Err(()); }
        let mut have: HashSet<u32> = chosen.iter().map(|c| c.0).collect();
        if stop() { return Err(()); }
        // called: compiled at a call (a speculative build is installed at its first call), and not
        // a slot the startup image put in that no call reached since. A slot only inlined into
        // other code was not called, and neither were the calls to it in the code taken here.
        let not_called = crate::jit::prelinked_not_called(u);
        if stop() { return Err(()); }
        let ran = |c: u32| {
            let f = &u.fns[c as usize];
            f.compiled && f.spec_state != 1 && !not_called.contains(&c)
        };
        while resume.at < chosen.len() {
            // (each slot a store read of its code and its callees' keys: asked at every one)
            if stop() { return Err(()); }
            let k = chosen[resume.at].1;
            let payload = self.image_payload(k, pend);
            let callees: Vec<u32> = payload.as_deref().and_then(call_targets)
                .unwrap_or_default().into_iter().filter_map(|b| by_bytes.get(b).copied()).collect();
            for (j, c) in callees.into_iter().enumerate() {
                if j % 16 == 15 && stop() { return Err(()); }
                if (c as usize) >= u.fns.len() || have.contains(&c) || !ran(c) || relax_codegen::interp::is_entry(u.fns[c as usize].code) || not_in_image(u, c) { continue; }
                have.insert(c);
                if let Some((k, crates)) = self.image_slot_entry(u, c, pend) {
                    chosen.push((c, k, crates));
                }
            }
            // A yield inside the callee loop retries this caller. `have` includes its additions.
            resume.at += 1;
        }
        let added = chosen.len() - resume.initial_chosen;
        if self.verbose && added > 0 {
            eprintln!("relax cache: startup image: {} slots its code calls added", added);
        }
        Ok(())
    }

    /// The entries of kind `kind` recorded this run (not yet written): key to their position in
    /// `pending` (the last of a key's records).
    fn index_pending(&self, kind: u32, index: &mut HashMap<u128, usize>, stop: &dyn Fn() -> bool) -> Result<(), ()> {
        for (i, e) in self.pending.iter().enumerate() {
            if i % 4096 == 4095 && stop() { return Err(()); }
            if e.1.kind == kind { index.insert(e.1.key, i); }
        }
        Ok(())
    }

    /// A code entry's payload: recorded this run (not yet written), or in the index.
    fn image_payload<'a>(&'a self, k: u128, pend: &HashMap<u128, usize>) -> Option<Payload<'a>> {
        #[cfg(test)]
        self.image_reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Some(&i) = pend.get(&k) {
            return Some(Payload::Mapped(&self.pending[i].1.payload));
        }
        // (checksummed: a corrupt stored entry must not enter a fresh image's checksum)
        match self.image_get_checked(k) {
            // (empty: a rejected body's entry, reject_verdict)
            Some((KIND_CODE, p)) if !p.is_empty() => Some(p),
            _ => None,
        }
    }

    fn image_get_checked(&self, key: u128) -> Option<(u32, Payload<'_>)> {
        #[cfg(test)]
        self.image_reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.get_checked(key)
    }

    /// Whether a code entry's dependency certificate holds by its fast path (the crates it names
    /// have the fingerprints it was made with).
    fn cert_fast_path(&self, payload: &[u8]) -> bool {
        (|| {
            let mut d = D { b: payload, p: 0 };
            if d.u32()? != ENTRY_VERSION {
                return None;
            }
            d.str()?;
            let (_, nounwind_end) = skip_build_inputs(&mut d)?;
            let mut d = D { b: payload, p: nounwind_end };
            let nc = d.u32()? as usize;
            let mut idents = Vec::with_capacity(nc.min(64));
            for _ in 0..nc {
                idents.push(d.u128()?);
            }
            let fps = d.u128()?;
            Some(self.cert_fps(&idents) == Some(fps))
        })().unwrap_or(false)
    }
}

/// The startup image section of a manifest ("PLIB" after the slot list; its slots' pending lists
/// are written empty, unused at the link, but O3 code's: the callees it kept as calls, registered
/// at the link -- jit.rs cached_tier1; each slot ends with its entry's digest gate tail, gate.rs;
/// older images -- PLIA's know no body-word calls (IMG_BODY), PLI9's slots carry no digests,
/// PLI8's no pending slots, PLI7's no payload checksum -- are not read: the manifest is written
/// again with a new one).
pub(super) const IMAGE_MAGIC: u32 = 0x4249_4c50;

/// A loaded manifest's image section, read in place: the store it is mapped from stays open.
pub(super) struct ManifestImage {
    pub(super) _store: std::sync::Arc<Store>,
    pub(super) at: usize,
    pub(super) len: usize,
}

impl ManifestImage {
    pub(super) fn bytes(&self) -> &'static [u8] {
        // the Arc keeps the store (and so the mapping) alive; callers hold a clone of it
        unsafe { std::slice::from_raw_parts(self.at as *const u8, self.len) }
    }
}

/// Byte strings numbered in first-seen order (an image's identity tables).
#[derive(Default)]
struct Interned {
    list: Vec<Vec<u8>>,
    at: HashMap<Vec<u8>, u32>,
}

impl Interned {
    fn id(&mut self, b: &[u8]) -> u32 {
        if let Some(&i) = self.at.get(b) {
            return i;
        }
        let i = self.list.len() as u32;
        self.list.push(b.to_vec());
        self.at.insert(b.to_vec(), i);
        i
    }
}

/// Indices into this attempt's pending entries. A spill invalidates all three.
#[derive(Default)]
struct ImagePending {
    code: HashMap<u128, usize>,
    data: HashMap<u128, usize>,
    constants: HashMap<u128, usize>,
}

/// What an image build makes along the way (build_image): freed off the owner thread.
#[derive(Default)]
struct ImageWork {
    chosen: Vec<(u32, u128, Vec<u32>)>,
    by_bytes: HashMap<Vec<u8>, u32>,
    in_image: std::collections::HashSet<Vec<u8>>,
    tab: ImageTables,
    slots: E,
    blob: Vec<u8>,
    data: ImageData,
    thunk_keys: Vec<u32>,
    key_crates: Vec<Option<Vec<u32>>>,
}

/// An image's identity tables: slot keys, symbols and files, each once.
#[derive(Default)]
struct ImageTables {
    keys: Interned,
    syms: Interned,
    files: Interned,
    crates: Vec<u32>,
    crate_at: HashMap<u32, u32>,
}

impl ImageTables {
    /// One encoded symbol (`enc_sym`: tag, identity, offset) as a symbol table entry (its bytes as
    /// they are: `link_sym` reads them).
    fn sym(&mut self, d: &mut D) -> Option<u32> {
        let s = d.p;
        skip_sym(d, false)?;
        Some(self.syms.id(&d.b[s..d.p]))
    }
}

/// Reads past one encoded symbol (`enc_sym`). None: a kind the image does not hold, and the slot
/// naming it stays out of the image (linked from the cache instead). `inner`: the symbol a made
/// cell names (a vtable's, never another made cell).
fn skip_sym(d: &mut D, inner: bool) -> Option<()> {
    match d.u8()? {
        1 | 5 | 9 | 19 => {
            d.str()?;
        }
        2 | 10 => {
            d.u128()?;
        }
        3 | 4 => skip_def(d, &mut no_atoms)?,
        6 => {
            skip_file(d, &mut no_atoms)?;
            d.u32()?;
            d.str()?;
        }
        7 | 12 => skip_fnkey(d, 0, &mut no_atoms)?,
        13 => {
            skip_fnkey(d, 0, &mut no_atoms)?;
            for _ in 0..d.u32()? { skip_fnkey(d, 0, &mut no_atoms)?; }
        }
        8 => {
            d.u64()?;
            d.u64()?;
            d.u32()?;
        }
        // a `#[thread_local]` static's offset: the code's shape and the static. The load places it
        // again (link_symbol) and refuses another shape, as a link from the cache does; it links
        // the symbol with the statics (is_static_sym): the place needs the static's initial value
        11 => {
            d.u8()?;
            skip_def(d, &mut no_atoms)?;
        }
        // a vtable's made cell, by the vtable's own symbol: the load links the vtable and takes
        // its cell (link_symbol), as a link from the cache does. Code that makes a trait object
        // names one, so it was most of the slots an image build left out (11-26: 496-543 of
        // 688-742 per build of a large app, three in four of a warm start's links before the
        // first frame).
        28 if !inner => skip_sym(d, true)?,
        _ => return None,
    }
    d.u64()?;
    Some(())
}

/// A data object's pointer word in an image: another data object of the image (index, addend),
/// or a symbol of its table.
const DATA_OBJ: u8 = 0;
const DATA_SYM: u8 = 1;
/// An image data relocation record: offset u32, target u8, index u32, addend u64.
const DREL_SIZE: usize = 17;

/// The data objects of an image being built: by key, the ones still to read, and the symbols
/// (table index) that name each.
#[derive(Default)]
struct ImageData {
    objs: Vec<DataRec>,
    at: HashMap<u128, u32>,
    queue: Vec<u32>,
    sym: Vec<(u32, u32)>,
    /// static symbols and the object of their cached initial value
    statics: Vec<(u32, u32)>,
}

#[derive(Default)]
struct DataRec {
    key: u128,
    /// read, and every object it points to is too
    ok: bool,
    align: u64,
    name: Option<Vec<u8>>,
    bytes: Vec<u8>,
    rel: Vec<(u32, u8, u32, u64)>,
}

impl ImageData {
    /// The object keyed `k` (queued to be read on first sight).
    fn index(&mut self, k: u128) -> u32 {
        if let Some(&o) = self.at.get(&k) {
            return o;
        }
        let o = self.objs.len() as u32;
        self.objs.push(DataRec { key: k, ..Default::default() });
        self.at.insert(k, o);
        self.queue.push(o);
        o
    }

    /// An object pointing to one that could not be read cannot be placed either.
    /// None: `stop` said yes (asked every 256 objects of each round).
    fn settle(&mut self, stop: &dyn Fn() -> bool) -> Option<()> {
        loop {
            let mut changed = false;
            for o in 0..self.objs.len() {
                if o % 256 == 255 && stop() { return None; }
                if self.objs[o].ok && self.objs[o].rel.iter().any(|&(_, t, x, _)| t == DATA_OBJ && !self.objs[x as usize].ok) {
                    self.objs[o].ok = false;
                    changed = true;
                }
            }
            if !changed {
                return Some(());
            }
        }
    }

    /// The bytes `encode` writes.
    fn encoded_len(&self) -> usize {
        let objs = self.objs.iter().map(|r| 17 + if r.ok { 8 + 1 + r.name.as_ref().map_or(0, |n| 4 + n.len()) + 4 + r.bytes.len() + 4 + r.rel.len() * 17 } else { 0 }).sum::<usize>();
        let ok = |list: &[(u32, u32)]| 4 + 8 * list.iter().filter(|&&(_, o)| self.objs[o as usize].ok).count();
        4 + objs + ok(&self.sym) + ok(&self.statics)
    }

    /// None: `stop` said yes (asked every 64 objects)
    fn encode(&self, e: &mut E, stop: &dyn Fn() -> bool) -> Option<()> {
        e.u32(self.objs.len() as u32);
        for (i, r) in self.objs.iter().enumerate() {
            if i % 64 == 63 && stop() { return None; }
            e.u128(r.key);
            e.u8(r.ok as u8);
            if !r.ok {
                continue;
            }
            e.u64(r.align);
            match &r.name {
                Some(n) => {
                    e.u8(1);
                    e.bytes(n);
                }
                None => e.u8(0),
            }
            e.bytes(&r.bytes);
            e.u32(r.rel.len() as u32);
            for &(off, t, x, add) in &r.rel {
                e.u32(off);
                e.u8(t);
                e.u32(x);
                e.u64(add);
            }
        }
        for list in [&self.sym, &self.statics] {
            let ok: Vec<_> = list.iter().filter(|&&(_, o)| self.objs[o as usize].ok).collect();
            e.u32(ok.len() as u32);
            for &&(s, o) in &ok {
                e.u32(s);
                e.u32(o);
            }
        }
        Some(())
    }
}

/// Relocation targets in an image: a slot's table word, its thunk, a symbol, or the fixed values;
/// a call through a slot's thunk or its body word.
const IMG_SLOT: u8 = 0;
const IMG_THUNK: u8 = 1;
const IMG_SYM: u8 = 2;
const IMG_TLS_KEY: u8 = 3;
const IMG_TLS_SLOW: u8 = 4;
const IMG_RESUME: u8 = 5;
const IMG_CALL: u8 = 6;
const IMG_BODY: u8 = 7;

/// One slot of a startup image, from code entry `entry` (key `entry_key`, slot key encoding
/// `key`): appended to `out` (its record) and `blob` (its code) unless the payload does not
/// decode, or names a crate this program does not have. `crates`:
/// the crates its key names (the certificate's are added).
#[allow(clippy::too_many_arguments)]
/// The callee identities (key encodings) of code entry `payload`'s call and slot-word relocations.
fn call_targets(payload: &[u8]) -> Option<Vec<&[u8]>> {
    let mut d = D { b: payload, p: 0 };
    if d.u32()? != ENTRY_VERSION {
        return None;
    }
    d.str()?;
    d.u8()?;
    // inlined slots, pending slots
    for _ in 0..2 {
        let ni = d.u32()?;
        for _ in 0..ni { d.bytes()?; }
    }
    let n = d.u32()?;
    for _ in 0..n { d.bytes()?; d.u8()?; }
    let nc = d.u32()?;
    for _ in 0..nc { d.u128()?; }
    d.u128()?;
    let n = d.u32()?;
    for _ in 0..n { d.bytes()?; d.u128()?; }
    d.bytes()?;
    let nr = d.u32()? as usize;
    let mut out = Vec::new();
    let mut scratch = ImageTables::default();
    let mut keys = Vec::new();
    for _ in 0..nr {
        d.u32()?;
        kind_of(d.u8()?)?;
        match d.b.get(d.p).copied()? {
            tag @ (20 | 21 | 25 | 26 | 27 | 31) => {
                d.u8()?;
                let key = read_callee(&mut d, tag, &mut keys, Some)?;
                if callee_tag(tag) != 21 { out.push(key); }
            }
            22..=24 => { d.u8()?; }
            _ => { scratch.sym(&mut d)?; }
        }
    }
    Some(out)
}

fn image_slot(tab: &mut ImageTables, out: &mut E, blob: &mut Vec<u8>, entry_key: u128, sum: u64, key: Vec<u8>, payload: &[u8], crates: &mut Vec<u32>, crate_by_ident: &HashMap<u128, u32>, retarget: &dyn Fn(&[u8]) -> bool) -> Option<()> {
    let mut d = D { b: payload, p: 0 };
    if d.u32()? != ENTRY_VERSION {
        return None;
    }
    d.str()?;
    let tier = d.u8()?;
    let ni = d.u32()?;
    let mut inl = Vec::with_capacity(ni as usize);
    for _ in 0..ni {
        inl.push(tab.keys.id(d.bytes()?));
    }
    // (provisional code's pending slots: recorded, not used at the link -- the image's list is
    // written empty; O3 code's are the callees it kept as calls, registered at the link)
    let mut kept = Vec::new();
    for _ in 0..d.u32()? {
        let b = d.bytes()?;
        if tier == TIER_O3 {
            kept.push(tab.keys.id(b));
        }
    }
    let n = d.u32()?;
    for _ in 0..n {
        d.bytes()?;
        d.u8()?;
    }
    let nc = d.u32()?;
    for _ in 0..nc {
        crates.push(*crate_by_ident.get(&d.u128()?)?);
    }
    d.u128()?;
    let n = d.u32()?;
    for _ in 0..n {
        d.bytes()?;
        d.u128()?;
    }
    let code = d.bytes()?;
    let code_len = cached_code_len(code, tier)?;
    let nr = d.u32()? as usize;
    let mut rel: Vec<(u32, u8, u8, u32)> = Vec::with_capacity(nr);
    // per callee key the list wrote, in order: whether it is retargeted, and its key's id
    let mut keys = Vec::new();
    for _ in 0..nr {
        let at = d.u32()?;
        let kind = d.u8()?;
        kind_of(kind)?;
        let tag = d.b.get(d.p).copied()?;
        match tag {
            t if is_callee_tag(t) => {
                d.u8()?;
                let (twin, key) = read_callee(&mut d, tag, &mut keys, |t| {
                    let twin = retarget(t);
                    Some((twin, tab.keys.id(if twin { &t[1..] } else { t })))
                })?;
                if twin { crate::jit::TWIN_RETARGETS.fetch_add(1, std::sync::atomic::Ordering::Relaxed); }
                rel.push((at, kind, match callee_tag(tag) { 20 => IMG_SLOT, 25 => IMG_CALL, RELOC_BODY => IMG_BODY, _ => IMG_THUNK }, key));
            }
            22..=24 => {
                d.u8()?;
                rel.push((at, kind, IMG_TLS_KEY + (tag - 22), 0));
            }
            _ => rel.push((at, kind, IMG_SYM, tab.sym(&mut d)?)),
        }
    }
    let raw = crate::jit::PcMap::decode(d.bytes()?);
    let nf = d.u32()? as usize;
    let mut files = Vec::with_capacity(nf);
    for _ in 0..nf {
        let start = d.p;
        d.u128()?;
        files.push(tab.files.id(&payload[start..d.p]));
    }
    // the digest gate's tail (gate.rs), last in the entry: kept as it is (its contexts name the
    // inlined keys by position, which the slot keeps)
    let gate = &payload[d.p..];
    crates.sort_unstable();
    crates.dedup();
    let key = tab.keys.id(&key);
    let mut e = E::default();
    e.u128(entry_key);
    e.u64(sum);
    e.u32(key);
    e.u8(tier);
    e.u32(inl.len() as u32);
    for k in inl {
        e.u32(k);
    }
    e.u32(kept.len() as u32);
    for k in kept {
        e.u32(k);
    }
    e.u32(crates.len() as u32);
    for &c in crates.iter() {
        let next = tab.crates.len() as u32;
        let i = *tab.crate_at.entry(c).or_insert(next);
        if i == next {
            tab.crates.push(c);
        }
        e.u32(i);
    }
    e.u32(blob.len() as u32);
    e.u32(code.len() as u32);
    // the code without its unwind trailer (the trailer stays in the image: Unit::unwind_at)
    e.u32(code_len as u32);
    e.u32(rel.len() as u32);
    for (at, kind, t, ix) in rel {
        e.u32(at);
        e.u8(kind);
        e.u8(t);
        e.u32(ix);
    }
    // the pc map as this run's maps hold it (jit.rs PcMap), positions naming image files
    let mut pc = Vec::with_capacity(raw.len() * 3);
    crate::jit::PcMap::encode_to(&mut pc, raw.into_iter().map(|(o, p)| (o, (files.get(relax_backend::rir::pos_file(p) as usize).copied().unwrap_or(u32::MAX) as u64) << 32 | (p & 0xffff_ffff) | (p & !relax_backend::rir::pos_plain(u64::MAX)))));
    e.bytes(&pc);
    e.bytes(gate);
    blob.extend_from_slice(code);
    out.0.extend_from_slice(&e.0);
    Some(())
}

// Skipping encoded identities without resolving them (enc_* / dec_* mirror these); `v` sees
// the crates and files they name (`key_crates`).

/// What an encoded identity names that a later run may not have: a crate (by its identity) or
/// a file version (enc_file's identity: path, text and owner).
#[derive(Clone, Copy)]
pub(crate) enum Atom {
    Crate(u128),
    File(u128),
}

/// A visitor that ignores what a skip sees.
pub(super) fn no_atoms(_: Atom) {}

fn skip_def(d: &mut D, v: &mut dyn FnMut(Atom)) -> Option<()> {
    v(Atom::Crate(d.u128()?));
    d.u128()?;
    Some(())
}

fn skip_file(d: &mut D, v: &mut dyn FnMut(Atom)) -> Option<()> {
    v(Atom::File(d.u128()?));
    Some(())
}

fn skip_tys(d: &mut D, depth: u32, v: &mut dyn FnMut(Atom)) -> Option<()> {
    let n = d.u32()?;
    for _ in 0..n {
        skip_ty(d, depth + 1, v)?;
    }
    Some(())
}

fn skip_region(d: &mut D, _v: &mut dyn FnMut(Atom)) -> Option<()> {
    match d.u8()? {
        0 => {}
        1 => {
            d.u32()?;
            d.u32()?;
        }
        _ => return None,
    }
    Some(())
}

fn skip_regions(d: &mut D, v: &mut dyn FnMut(Atom)) -> Option<()> {
    let n = d.u32()?;
    for _ in 0..n {
        skip_region(d, v)?;
    }
    Some(())
}

fn skip_const(d: &mut D, depth: u32, v: &mut dyn FnMut(Atom)) -> Option<()> {
    if depth > 64 {
        return None;
    }
    match d.u8()? {
        0 => {
            skip_ty(d, depth + 1, v)?;
            match d.u8()? {
                0 => {
                    d.u8()?;
                    d.u128()?;
                }
                1 => {
                    let n = d.u32()?;
                    for _ in 0..n {
                        skip_const(d, depth + 1, v)?;
                    }
                }
                _ => return None,
            }
        }
        1 => {
            d.u8()?;
            d.u8()?;
            skip_def(d, v)?;
            let n = d.u32()?;
            for _ in 0..n {
                match d.u8()? {
                    0 => skip_ty(d, depth + 1, v)?,
                    1 => skip_const(d, depth + 1, v)?,
                    2 => skip_region(d, v)?,
                    _ => return None,
                }
            }
        }
        2 => {
            d.u32()?;
        }
        3 => {
            d.u32()?;
            d.u32()?;
        }
        _ => return None,
    }
    Some(())
}

// Mirrors Cache::enc_ty tag for tag: a skip that stops short or runs long cuts the key bytes of
// every symbol and closure parent after it (the cache::tests::skip_matches_encoding test holds
// the two together).
fn skip_ty(d: &mut D, depth: u32, v: &mut dyn FnMut(Atom)) -> Option<()> {
    if depth > 64 {
        return None;
    }
    match d.u8()? {
        1 | 2 | 3 | 6 => {}
        4 | 5 => {
            d.u8()?;
        }
        7 => skip_tys(d, depth, v)?,
        8 => {
            skip_ty(d, depth + 1, v)?;
            skip_const(d, depth + 1, v)?;
        }
        9 => skip_ty(d, depth + 1, v)?,
        10 => {
            d.u8()?;
            skip_region(d, v)?;
            skip_ty(d, depth + 1, v)?;
        }
        11 => {
            d.u8()?;
            skip_ty(d, depth + 1, v)?;
        }
        12 | 14 => {
            skip_def(d, v)?;
            skip_regions(d, v)?;
            skip_tys(d, depth, v)?;
        }
        13 => {
            skip_tys(d, depth, v)?;
            skip_ty(d, depth + 1, v)?;
            d.u8()?;
            d.u8()?;
            d.u8()?;
            d.u32()?;
        }
        17 | 29 => {
            skip_file(d, v)?;
            d.u32()?;
            d.u64()?;
            skip_ty(d, depth + 1, v)?;
            skip_ty(d, depth + 1, v)?;
            skip_ty(d, depth + 1, v)?;
            skip_ty(d, depth + 1, v)?;
        }
        18 => {
            d.u8()?;
            d.u8()?;
            skip_def(d, v)?;
            skip_regions(d, v)?;
            skip_tys(d, depth, v)?;
        }
        19 => {
            skip_def(d, v)?;
            skip_regions(d, v)?;
            skip_region(d, v)?;
            d.u32()?;
            skip_tys(d, depth, v)?;
            let n = d.u32()?;
            for _ in 0..n {
                d.u32()?;
                skip_def(d, v)?;
                skip_ty(d, depth + 1, v)?;
            }
            let n = d.u32()?;
            for _ in 0..n {
                skip_def(d, v)?;
            }
        }
        20 => skip_const(d, depth + 1, v)?,
        27 => skip_def(d, v)?,
        // a type its tree wrote before: its atoms were visited there
        TY_BACKREF => {
            d.u32()?;
        }
        28 | 30 => {
            skip_ty(d, depth + 1, v)?;
            d.u32()?;
            d.u64()?;
            skip_ty(d, depth + 1, v)?;
            skip_ty(d, depth + 1, v)?;
            skip_ty(d, depth + 1, v)?;
        }
        _ => return None,
    }
    Some(())
}

pub(crate) fn skip_fnkey(d: &mut D, depth: u32, v: &mut dyn FnMut(Atom)) -> Option<()> {
    if depth > 32 {
        return None;
    }
    match KeyKind::of(d.u8()?)? {
        KeyKind::Inst => {
            skip_def(d, v)?;
            skip_tys(d, 0, v)
        }
        KeyKind::ClosureInFile => {
            skip_file(d, v)?;
            d.u32()?;
            d.u64()?;
            skip_fnkey(d, depth + 1, v)
        }
        // a closure by its owner's ordinal and its text (cache.rs closure_ordinal)
        KeyKind::Closure => {
            d.u32()?;
            d.u64()?;
            skip_fnkey(d, depth + 1, v)
        }
        KeyKind::Glue => {
            // a kind below 0xFF is one byte; 0xFF escapes to a u32 (cache.rs enc_fnkey)
            if d.u8()? == 0xFF {
                d.u32()?;
            }
            skip_ty(d, 0, v)
        }
        KeyKind::Shim => {
            let tag = d.u8()?;
            skip_def(d, v)?;
            match tag {
                0 => {}
                1 => {
                    d.u8()?;
                }
                2 | 4 | 5 => skip_ty(d, 0, v)?,
                3 => {
                    skip_def(d, v)?;
                    d.u8()?;
                }
                _ => return None,
            }
            skip_tys(d, 0, v)
        }
        // an unverified-mode twin: its base's key
        KeyKind::Twin => skip_fnkey(d, depth + 1, v),
        // a sandboxed twin: its domain's name and its base's key
        KeyKind::Sandbox => {
            d.str()?;
            skip_fnkey(d, depth + 1, v)
        }
        // a constant-evaluation twin: its base's key
        KeyKind::Ctfe => skip_fnkey(d, depth + 1, v),
    }
}


/// A slot installed from the startup image: its code (linked, at `at`), unwind trailer, pc map
/// and the slots its body inlined.
pub(crate) struct PrelinkedSlot {
    pub id: u32,
    pub at: u64,
    pub len: u32,
    /// its unwind trailer, read in place from the image (Unit::unwind_at)
    pub trailer: &'static [u8],
    pub pc: crate::jit::PcMap,
    /// the slots its code took in, at every tier: a live patch of one builds this code again
    /// (reload: `inlined_into`), which a copy inlined unguarded relies on (opt::unguard_prefix)
    pub inlined: Vec<u32>,
    /// O3 code: the callees its build kept as calls for lack of a body (jit cached_tier1)
    pub kept: Vec<u32>,
    /// tier-1 (O3) code (cache.rs TIER_O3)
    pub o3: bool,
    /// a live session: the patch flags and copy versions its code reads (jit note_guard_reads)
    pub guards: Vec<relax_backend::rir::Sym>,
    /// what its code references, as linked here (jit CodeTables::refs: the real-time walk)
    pub refs: crate::jit::CodeRefs,
    /// O2 code (cache.rs TIER_O2): no O2 build for it this run
    pub o2: bool,
    /// baseline code (cache.rs TIER_BASE): built again at O2 after the first present
    pub base: bool,
    /// provisional code (cache.rs TIER_PROVISIONAL): its level (baseline 0, O1 1, O2 2), for the
    /// run summary's count of builds started for such slots (jit note_linked_provisional)
    pub provisional: Option<u8>,
    /// the kind of its key (its encoding's first byte), for what the install decides by it before
    /// the identity is decoded
    pub kind: Option<KeyKind>,
    /// the tier decision an earlier run stored for its code below O3 (Cache::tier_verdict_key; O3
    /// code: None, unused)
    pub verdict: TierVerdict,
    /// what its code was built from (gate.rs: its entry's digests)
    pub digest: Option<std::sync::Arc<crate::gate::CodeDigest>>,
}

impl PrelinkedSlot {
    /// Its calls and loops are counted for O3 (jit arm_counters), as its key's kind says.
    pub fn counted(&self) -> bool {
        self.kind.is_some_and(KeyKind::counted)
    }
}

/// One slot record of a loaded image (ranges into the flat arrays of `Img`).
struct ImgSlot {
    entry: u128,
    /// the checksum of the entry payload its code is (the store index's sum64): the entry under
    /// `entry` may since have been replaced by another payload (recorded again once a slot its
    /// code inlined changed), whose certificate says nothing about this code
    sum: u64,
    key: u32,
    tier: u8,
    inl: (usize, usize),
    /// O3 code: the callees it kept as calls for lack of a body
    kept: (usize, usize),
    crates: (usize, usize),
    /// its code entry's bytes in the blob (offset, length), and the length of its code without
    /// the unwind trailer that ends them
    code: (usize, usize),
    code_n: usize,
    /// byte ranges of its relocation records (REL_SIZE each) and its pc map (PcMap's bytes) in
    /// the image, read in place
    rel: (usize, usize),
    pc: (usize, usize),
    /// its digest gate tail (gate.rs)
    gate: (usize, usize),
}

/// An image relocation record: offset u32, kind u8, target u8, index u32.
const REL_SIZE: usize = 10;
/// No slot for an image key (not made: no installed slot names it; or its key did not decode).
const NO_SLOT: u32 = u32::MAX;

/// Whether slot `id`'s bit is set in `bits`.
fn has_bit(bits: &[u64], id: u32) -> bool {
    bits.get((id / 64) as usize).is_some_and(|w| w & (1u64 << (id % 64)) != 0)
}

/// Sets slot `id`'s bit in `bits` (grown to hold it).
fn set_bit(bits: &mut Vec<u64>, id: u32) {
    let w = (id / 64) as usize;
    if bits.len() <= w { bits.resize(w + 1, 0); }
    bits[w] |= 1u64 << (id % 64);
}

/// A loaded startup image, read in place, and what this run resolved of it so far.
struct Img {
    crate_ok: Vec<bool>,
    crate_ident: Vec<u128>,
    /// per key: every crate it names is unchanged, so it decodes (the others are decoded before
    /// any slot is linked to them: `prelink`)
    key_ok: Vec<bool>,
    keys: Vec<&'static [u8]>,
    /// the key indices in the order of their bytes (u32 each)
    sorted: &'static [u8],
    syms: Vec<&'static [u8]>,
    files: Vec<&'static [u8]>,
    slots: Vec<ImgSlot>,
    flat: Vec<u32>,
    /// keys of the functions thunk symbols name (their slots are made with the others)
    thunks: Vec<u32>,
    /// the image (relocation records and pc entries are read from it in place)
    bytes: &'static [u8],
    blob: &'static [u8],
    /// per key: its slot in this run (NO_SLOT: none)
    slot: Vec<u32>,
    /// per symbol: what it resolved to (img_sym, place_data)
    sym_sym: Vec<Option<Option<relax_backend::rir::Sym>>>,
    /// the data objects (place_data), and the object each symbol names (NO_SLOT: none)
    data: Vec<ImgData>,
    sym_obj: Vec<u32>,
    /// static symbols and the object of their cached initial value (placed with the data, so
    /// the static's initialization links it from there)
    static_obj: Vec<(u32, u32)>,
    /// the image's files in this run (img_files), and the store that keeps the image mapped
    pc_files: Option<std::sync::Arc<crate::jit::PcFiles>>,
    store: std::sync::Arc<Store>,
    /// per relocation (its record's position in the image): the writable block made for it (`img_sym`)
    fresh: HashMap<usize, relax_backend::rir::Sym>,
    /// slots placed (or found with code) so far
    seen: HashSet<u32>,
    changed: u64,
    /// slots naming a changed crate whose code entry is still this run's (prelinked)
    rekeyed: u64,
    /// their check's ns
    t_check: u64,
    failed: u64,
    had_code: u64,
    t_syms: u64,
    /// (trace) per symbol tag: resolve ns and count; place_data ns
    t_tag: [(u64, u32); 10],
    t_place: u64,
    /// the symbols part of the prelink time is measured (verbose: a clock read per symbol
    /// otherwise costs thousands of clock reads at every warm start)
    timed: bool,
}

/// A startup image's crates as it was made from: (identity, fingerprint) each.
pub(super) fn image_crates(img: &[u8]) -> Option<Vec<(u128, u128)>> {
    let mut d = D { b: img, p: 0 };
    let nc = d.u32()? as usize;
    let mut out = Vec::with_capacity(nc.min(1 << 16));
    for _ in 0..nc { out.push((d.u128()?, d.u128()?)); }
    Some(out)
}

/// Reads a startup image (`build_image`'s layout); `crate_ok(ident, fp)`: whether that crate is
/// in this program with that fingerprint.
fn parse_image(img: &'static [u8], store: std::sync::Arc<Store>, crate_ok: impl Fn(u128, u128) -> bool) -> Option<Img> {
    let mut d = D { b: img, p: 0 };
    let nc = d.u32()? as usize;
    let mut ok = Vec::with_capacity(nc.min(1 << 16));
    let mut crate_ident = Vec::with_capacity(nc.min(1 << 16));
    for _ in 0..nc {
        let ident = d.u128()?;
        let fp = d.u128()?;
        ok.push(crate_ok(ident, fp));
        crate_ident.push(ident);
    }
    let mut tables: [Vec<&'static [u8]>; 3] = Default::default();
    for t in tables.iter_mut() {
        let n = d.u32()? as usize;
        t.reserve(n.min(1 << 20));
        for _ in 0..n {
            t.push(d.bytes()?);
        }
    }
    let nsorted = d.u32()? as usize;
    if nsorted != tables[0].len() {
        return None;
    }
    let sorted = d.take(nsorted.checked_mul(4)?)?;
    let nthunks = d.u32()? as usize;
    let mut thunks = Vec::with_capacity(nthunks.min(1 << 20));
    for _ in 0..nthunks {
        let k = d.u32()?;
        if k as usize >= tables[0].len() { return None; }
        thunks.push(k);
    }
    // per key: whether every crate it names is unchanged (else it may not decode in this run)
    let mut key_ok = Vec::with_capacity(tables[0].len());
    for _ in 0..tables[0].len() {
        let n = d.u32()?;
        let mut all = n != u32::MAX;
        for _ in 0..if all { n } else { 0 } {
            all &= ok.get(d.u32()? as usize) == Some(&true);
        }
        key_ok.push(all);
    }
    let nd = d.u32()? as usize;
    let mut data = Vec::with_capacity(nd.min(1 << 20));
    for _ in 0..nd {
        let key = d.u128()?;
        if d.u8()? == 0 {
            data.push(ImgData { key, ok: false, align: 1, name: None, bytes: &[], rel: (0, 0) });
            continue;
        }
        let align = d.u64()?;
        // an alignment from disk is a power of two no larger than a page (the layout below
        // rounds by it): anything else is a corrupt image, a miss
        if !data_align_ok(align) {
            return None;
        }
        let name = match d.u8()? {
            0 => None,
            _ => Some(d.bytes()?),
        };
        let bytes = d.bytes()?;
        let nr = d.u32()? as usize;
        let rel = (d.p, d.p.checked_add(nr.checked_mul(DREL_SIZE)?)?);
        d.take(rel.1 - rel.0)?;
        // every pointer word a data relocation writes lies inside its object
        for at in (rel.0..rel.1).step_by(DREL_SIZE) {
            let off = u32::from_le_bytes(d.b.get(at..at + 4)?.try_into().ok()?) as usize;
            if !drel_in_object(off, bytes.len()) {
                return None;
            }
        }
        data.push(ImgData { key, ok: true, align, name, bytes, rel });
    }
    let mut sym_obj = vec![NO_SLOT; tables[1].len()];
    for _ in 0..d.u32()? {
        let s = d.u32()? as usize;
        let o = d.u32()?;
        if s >= sym_obj.len() || o as usize >= data.len() {
            return None;
        }
        sym_obj[s] = o;
    }
    let mut static_obj = Vec::new();
    for _ in 0..d.u32()? {
        let s = d.u32()?;
        let o = d.u32()?;
        if s as usize >= sym_obj.len() || o as usize >= data.len() {
            return None;
        }
        static_obj.push((s, o));
    }
    let ns = d.u32()? as usize;
    let mut slots = Vec::with_capacity(ns.min(1 << 20));
    let mut flat = Vec::new();
    for _ in 0..ns {
        let entry = d.u128()?;
        let sum = d.u64()?;
        let key = d.u32()?;
        let tier = d.u8()?;
        let a = flat.len();
        for _ in 0..d.u32()? {
            flat.push(d.u32()?);
        }
        let inl = (a, flat.len());
        // (a provisional code's pending slots: not used at the link; O3 code's kept calls are)
        for _ in 0..d.u32()? {
            let k = d.u32()?;
            if tier == TIER_O3 {
                flat.push(k);
            }
        }
        let kept = (inl.1, flat.len());
        for _ in 0..d.u32()? {
            flat.push(d.u32()?);
        }
        let crates = (kept.1, flat.len());
        let off = d.u32()? as usize;
        let len = d.u32()? as usize;
        let code_n = d.u32()? as usize;
        if code_n > len {
            return None;
        }
        let nr = d.u32()? as usize;
        let rel = (d.p, d.p + nr.checked_mul(REL_SIZE)?);
        d.take(rel.1 - rel.0)?;
        let np = d.u32()? as usize;
        let pc = (d.p, d.p.checked_add(np)?);
        d.take(np)?;
        let ng = d.u32()? as usize;
        let gate = (d.p, d.p.checked_add(ng)?);
        d.take(ng)?;
        slots.push(ImgSlot { entry, sum, key, tier, inl, kept, crates, code: (off, len), code_n, rel, pc, gate });
    }
    let blob = d.bytes()?;
    let [keys, syms, files] = tables;
    Some(Img {
        crate_ok: ok,
        crate_ident,
        key_ok,
        slot: vec![NO_SLOT; keys.len()],
        sym_sym: vec![None; syms.len()],
        data,
        sym_obj,
        static_obj,
        pc_files: None,
        store,
        keys,
        sorted,
        syms,
        files,
        slots,
        flat,
        thunks,
        bytes: img,
        blob,
        fresh: HashMap::new(),
        seen: HashSet::new(),
        changed: 0,
        rekeyed: 0,
        t_check: 0,
        failed: 0,
        had_code: 0,
        t_syms: 0,
        t_tag: [(0, 0); 10],
        t_place: 0,
        timed: false,
    })
}

/// A data object of a loaded image (bytes and relocation records read in place).
struct ImgData {
    key: u128,
    ok: bool,
    align: u64,
    name: Option<&'static [u8]>,
    bytes: &'static [u8],
    rel: (usize, usize),
}

/// The index of the key encoded as `b` in an image's key table (`sorted`: the key indices in
/// the order of their bytes).
fn key_index(keys: &[&'static [u8]], sorted: &[u8], b: &[u8]) -> Option<usize> {
    let at = |i: usize| u32::from_le_bytes([sorted[i * 4], sorted[i * 4 + 1], sorted[i * 4 + 2], sorted[i * 4 + 3]]) as usize;
    let (mut lo, mut hi) = (0, sorted.len() / 4);
    while lo < hi {
        let mid = (lo + hi) / 2;
        let k = at(mid);
        match (*keys.get(k)?).cmp(b) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => return Some(k),
        }
    }
    None
}

/// A data object's alignment as an image may give it: a power of two, at most a page.
fn data_align_ok(align: u64) -> bool {
    align.is_power_of_two() && align <= 4096
}

/// A data relocation's pointer word [off, off + 8) lies inside an object of `len` bytes.
fn drel_in_object(off: usize, len: usize) -> bool {
    off.checked_add(8).is_some_and(|end| end <= len)
}

impl Img {
    /// The relocation record at image position `at` (offset, kind, target, index).
    fn rel_at(&self, at: usize) -> Option<(u32, RelocKind, u8, u32)> {
        let b = self.bytes.get(at..at + REL_SIZE)?;
        let u = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        Some((u(0), kind_of(b[4])?, b[5], u(6)))
    }

    /// The data relocation record at image position `at` (offset, target, index, addend).
    fn drel_at(&self, at: usize) -> (u32, u8, u32, u64) {
        let b = &self.bytes[at..at + DREL_SIZE];
        let u = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        (u(0), b[4], u(5), u64::from_le_bytes(b[9..17].try_into().unwrap()))
    }

    /// The slot image key `k` names in this run.
    fn slot_of(&self, k: u32) -> Option<u32> {
        self.slot.get(k as usize).copied().filter(|&s| s != NO_SLOT)
    }
}

/// The slots the prelinked startup image's keys name in this run (kept for the run; the store
/// keeps the image mapped): found by their encoded bytes, and the ones whose identity is still
/// encoded, decoded in image order by `decode_identities`.
pub(super) struct ImageIds {
    _store: std::sync::Arc<Store>,
    keys: Vec<&'static [u8]>,
    sorted: &'static [u8],
    /// per key: its slot (NO_SLOT: none, or its key did not decode)
    slot: Vec<u32>,
    /// the keys whose slots the prelink made, in image order (slots `first..`)
    pending: Vec<u32>,
    first: u32,
}

impl ImageIds {
    /// The slot of the image key encoded as `b`.
    pub(super) fn slot_of(&self, b: &[u8]) -> Option<u32> {
        let k = key_index(&self.keys, self.sorted, b)?;
        Some(self.slot[k]).filter(|&s| s != NO_SLOT)
    }

    /// The key slot `id` was made from, if the prelink made it and the key decoded.
    pub(super) fn bytes_of(&self, id: u32) -> Option<&'static [u8]> {
        let k = *self.pending.get(id.checked_sub(self.first)? as usize)? as usize;
        (self.slot[k] == id).then(|| self.keys[k])
    }
}

/// The store a startup image is mapped from, kept by the pc maps read from it.
struct KeepMapped(#[allow(dead_code)] std::sync::Arc<Store>);
// the store is only kept open (its mapping read-only, never written), not used
unsafe impl Send for KeepMapped {}
unsafe impl Sync for KeepMapped {}

/// How a slot of the image resolved: its slot (all identities resolved, or all but the statics
/// it names), or why it stays lazy.
enum Resolved { Ready(u32), NeedsStatics(u32), Lazy }

/// Static symbols (`enc_sym` tag 3): initializing one may run code.
fn is_static_sym(b: &[u8]) -> bool {
    // a static (3) or a thread-local's place (11), made from its static's initial value
    matches!(b.first(), Some(&3) | Some(&11))
}

impl Linker {
    /// The image's files in this run, for the pc maps read in place (made on first use).
    fn img_files(&mut self, u: &mut Unit, im: &mut Img) -> std::sync::Arc<crate::jit::PcFiles> {
        if let Some(f) = &im.pc_files {
            return f.clone();
        }
        let files = (0..im.files.len()).map(|ix| self.cache().dec_file(u, &mut D { b: im.files[ix], p: 0 }).unwrap_or(u32::MAX)).collect();
        // the pc maps of installed slots hold it: unit-lifetime state in the slot arena
        let files: Vec<u32> = files;
        let f = crate::zone_alloc::slots_with(|| std::sync::Arc::new(crate::jit::PcFiles { files: files.clone(), keep: Box::new(KeepMapped(im.store.clone())) }));
        im.pc_files = Some(f.clone());
        f
    }

    /// Resolves image symbol `ix` for relocation `ri` (memo; a promoted temporary's writable block
    /// -- tag 8 -- is made once per ordinal of `rw`, the blocks of the slot (or data object) being
    /// resolved, as link_entry does: never shared between slots).
    fn img_sym(&mut self, u: &mut Unit, im: &mut Img, ix: u32, ri: usize, rw: &mut Vec<relax_backend::rir::Sym>) -> Option<relax_backend::rir::Sym> {
        let ix = ix as usize;
        let &b = im.syms.get(ix)?;
        if b.first() != Some(&8) {
            if let Some(r) = im.sym_sym[ix] {
                return r;
            }
        }
        let t = if im.timed { crate::jit::wall_ns() } else { 0 };
        let r = self.link_symbol(u, &mut D { b, p: 0 }, rw);
        if im.timed {
            let e = &mut im.t_tag[(b.first().copied().unwrap_or(0) as usize).min(9)];
            e.0 += crate::jit::wall_ns() - t; e.1 += 1;
        }
        if b.first() == Some(&8) {
            if let Some(s) = r {
                im.fresh.insert(ri, s);
            }
        } else {
            im.sym_sym[ix] = Some(r);
        }
        if im.timed { im.t_syms += crate::jit::wall_ns() - t; }
        r
    }

    /// Places the image's data objects that the placeable slots' symbols reach as one block of
    /// data memory: their bytes copied in, their pointer words linked (to each other, and to
    /// symbols resolved once: img_sym; a static's initializer may run here, as link_data's
    /// would), registered in one go, and remembered as linked (`data_addr`: a later link of the
    /// same entry takes them). An object one of whose words does not resolve stays out, with the
    /// objects that point to it: their symbols link through link_data as before.
    fn place_data(&mut self, u: &mut Unit, im: &mut Img, need_sym: &[bool]) {
        let n = im.data.len();
        if n == 0 {
            return;
        }
        let mut reach = vec![false; n];
        let mut stack = Vec::new();
        let roots = im.sym_obj.iter().enumerate().filter(|&(_, &o)| o != NO_SLOT).map(|(s, &o)| (s, o)).chain(im.static_obj.iter().map(|&(s, o)| (s as usize, o)));
        for (s, o) in roots {
            if need_sym.get(s) == Some(&true) && !reach[o as usize] {
                reach[o as usize] = true;
                stack.push(o as usize);
            }
        }
        // (a static an object points to: the object of its initial value too)
        let mut static_of = vec![NO_SLOT; im.syms.len()];
        for &(s, o) in &im.static_obj {
            static_of[s as usize] = o;
        }
        while let Some(o) = stack.pop() {
            if !im.data[o].ok {
                continue;
            }
            for ri in (im.data[o].rel.0..im.data[o].rel.1).step_by(DREL_SIZE) {
                let (_, t, x, _) = im.drel_at(ri);
                let x = if t == DATA_OBJ { x } else { static_of.get(x as usize).copied().unwrap_or(NO_SLOT) };
                if (x as usize) < n && !reach[x as usize] {
                    reach[x as usize] = true;
                    stack.push(x as usize);
                }
            }
        }
        // addresses: an object linked already this run keeps its own; the rest in one block
        let mut addr = vec![0u64; n];
        let mut layout = Vec::new();
        let (mut total, mut max_align) = (0u64, 1u64);
        for o in 0..n {
            if !reach[o] || !im.data[o].ok {
                continue;
            }
            if let Some(&a) = self.cache().data_addr.get(&im.data[o].key) {
                addr[o] = a;
                continue;
            }
            let al = im.data[o].align.max(1);
            // (checked: a layout that overflows places nothing; parse_image bounded the alignment)
            let Some(off) = total.checked_add(al - 1).map(|t| t / al * al) else { return };
            layout.push((o, off));
            // one byte more than the object (Unit::data): no object ends where the next begins
            let Some(t) = off.checked_add(im.data[o].bytes.len() as u64 + 1) else { return };
            total = t;
            max_align = max_align.max(al);
        }
        if layout.is_empty() {
            return;
        }
        let base = u.data_block(total, max_align);
        for &(o, off) in &layout {
            addr[o] = base + off;
            let b = im.data[o].bytes;
            unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), (base + off) as *mut u8, b.len()) };
        }
        // pointer words: other objects by address now, symbols resolved
        let mut ok = vec![false; n];
        let mut words: Vec<Vec<(u32, u8, u32, i64, Option<relax_backend::rir::Sym>)>> = Vec::with_capacity(layout.len());
        for &(o, _) in &layout {
            let mut w = Vec::with_capacity((im.data[o].rel.1 - im.data[o].rel.0) / DREL_SIZE);
            let mut good = true;
            let mut rw = Vec::new();
            for ri in (im.data[o].rel.0..im.data[o].rel.1).step_by(DREL_SIZE) {
                let (off, t, x, add) = im.drel_at(ri);
                if !drel_in_object(off as usize, im.data[o].bytes.len()) {
                    good = false;
                    break;
                }
                if t == DATA_OBJ {
                    if (x as usize) >= n || addr[x as usize] == 0 {
                        good = false;
                        break;
                    }
                    w.push((off, t, x, add as i64, None));
                } else {
                    match self.img_sym(u, im, x, ri, &mut rw) {
                        Some(s) => w.push((off, t, x, 0, Some(s))),
                        None => {
                            good = false;
                            break;
                        }
                    }
                }
            }
            ok[o] = good;
            words.push(w);
        }
        // (objects linked earlier this run are as good as placed)
        let mut in_block = vec![false; n];
        for &(o, _) in &layout {
            in_block[o] = true;
        }
        for o in 0..n {
            if reach[o] && im.data[o].ok && addr[o] != 0 && !in_block[o] {
                ok[o] = true;
            }
        }
        // an object pointing to one that stays out stays out
        loop {
            let mut changed = false;
            for (k, &(o, _)) in layout.iter().enumerate() {
                if ok[o] && words[k].iter().any(|w| w.1 == DATA_OBJ && !ok[w.2 as usize]) {
                    ok[o] = false;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        // registered together; a pointer word to another object of the block names its symbol
        let placed: Vec<usize> = (0..layout.len()).filter(|&k| ok[layout[k].0]).collect();
        let mut batch_of = vec![u32::MAX; n];
        for (i, &k) in placed.iter().enumerate() {
            batch_of[layout[k].0] = i as u32;
        }
        let objs: Vec<(u64, u64, u64, Option<String>)> = placed.iter().map(|&k| {
            let o = layout[k].0;
            let d = &im.data[o];
            (addr[o], d.bytes.len() as u64, d.align.max(1), d.name.map(|b| String::from_utf8_lossy(b).into_owned()))
        }).collect();
        let outside: HashMap<usize, relax_backend::rir::Sym> = placed.iter().flat_map(|&k| words[k].iter()).filter(|w| w.1 == DATA_OBJ && batch_of[w.2 as usize] == u32::MAX)
            .filter_map(|w| Some((w.2 as usize, u.syms.data_at(addr[w.2 as usize])?))).collect();
        let syms = u.syms.add_data_batch(&objs, |i, syms| {
            let k = placed[i];
            let o = layout[k].0;
            words[k].iter().filter_map(|&(off, t, x, add, s)| {
                let s = if t == DATA_OBJ {
                    let b = batch_of[x as usize];
                    let base = if b != u32::MAX { syms[b as usize] } else { *outside.get(&(x as usize))? };
                    relax_backend::rir::Sym { id: base.id, off: add }
                } else {
                    s?
                };
                let v = u.syms.addr(s);
                unsafe { ((addr[o] + off as u64) as *mut u64).write_unaligned(v) };
                Some((off, s))
            }).collect()
        });
        let c = self.cache();
        c.data_addr.reserve(placed.len());
        for &k in &placed {
            let o = layout[k].0;
            c.data_addr.insert(im.data[o].key, addr[o]);
        }
        // the symbols that name them
        for s in 0..im.sym_obj.len() {
            let o = im.sym_obj[s];
            if o == NO_SLOT || !ok[o as usize] || im.sym_sym[s].is_some() {
                continue;
            }
            let b = im.syms[s];
            let off = b.get(17..25).map_or(0, |x| u64::from_le_bytes(x.try_into().unwrap())) as i64;
            let sym = match batch_of[o as usize] {
                u32::MAX => u.syms.data_at(addr[o as usize]),
                i => Some(syms[i as usize]),
            };
            if let Some(sym) = sym {
                im.sym_sym[s] = Some(Some(relax_backend::rir::Sym { id: sym.id, off }));
            }
        }
        self.cache().stats.prelink_data += placed.len() as u64;
    }

    /// Whether image slot `si` can be placed (its crates unchanged, its code entry indexed):
    /// the keys it names are then marked in `need`.
    /// `crates`: also that every crate the slot names is unchanged (else its key is checked:
    /// `prelink`'s candidates).
    fn img_live(&mut self, im: &Img, si: usize, need: &mut [bool], need_sym: &mut [bool], crates: bool) -> bool {
        let s = &im.slots[si];
        let in_range = s.code.0.checked_add(s.code.1).map_or(false, |e| e <= im.blob.len());
        if !in_range || crates && !im.flat[s.crates.0..s.crates.1].iter().all(|&c| im.crate_ok.get(c as usize) == Some(&true)) {
            return false;
        }
        // a build of the slot at a higher tier replaced its entry after this image was made (O3 over
        // the image's O2 code too, a verified O1 rebuild over its baseline): the slot is left lazy,
        // the first call links the entry (O2 code, marked: no build of it again). Prelinking the
        // image's lower-tier code would run it and build the entry's code again on every launch
        // (the image is made again past 2% of such slots: record_manifest).
        if !self.cache().image_tier_current(s.entry, s.sum, s.tier) {
            return false;
        }
        let nk = need.len();
        let mut mark = |k: u32| (k as usize) < nk && { need[k as usize] = true; true };
        if !mark(s.key) || !im.flat[s.inl.0..s.inl.1].iter().all(|&k| mark(k)) {
            return false;
        }
        for &k in &im.flat[s.kept.0..s.kept.1] {
            mark(k);
        }
        for ri in (s.rel.0..s.rel.1).step_by(REL_SIZE) {
            match im.rel_at(ri) {
                Some((_, _, IMG_SLOT | IMG_THUNK | IMG_CALL | IMG_BODY, ix)) => {
                    if !mark(ix) {
                        return false;
                    }
                }
                Some((_, _, IMG_SYM, ix)) => {
                    if let Some(x) = need_sym.get_mut(ix as usize) {
                        *x = true;
                    }
                }
                Some(_) => {}
                None => return false,
            }
        }
        true
    }

    /// Resolves the symbols of image slot `si` (its keys have slots by now); `statics`: also the
    /// statics it names (their initializers may run code).
    fn img_resolve(&mut self, u: &mut Unit, im: &mut Img, si: usize, statics: bool) -> Resolved {
        let (key, inl, rel) = {
            let s = &im.slots[si];
            (s.key, s.inl, s.rel)
        };
        let Some(id) = im.slot_of(key) else {
            im.failed += 1;
            return Resolved::Lazy;
        };
        if u.fns[id as usize].compiled {
            im.had_code += 1;
            return Resolved::Lazy;
        }
        if im.flat[inl.0..inl.1].iter().any(|&k| im.slot_of(k).is_none()) {
            im.failed += 1;
            return Resolved::Lazy;
        }
        let mut needs = false;
        let mut rw = Vec::new();
        for ri in (rel.0..rel.1).step_by(REL_SIZE) {
            let Some((_, _, t, ix)) = im.rel_at(ri) else {
                im.failed += 1;
                return Resolved::Lazy;
            };
            let ok = match t {
                IMG_SLOT | IMG_THUNK | IMG_CALL | IMG_BODY => im.slot_of(ix).is_some(),
                IMG_SYM if !statics && im.syms.get(ix as usize).map_or(false, |b| is_static_sym(b)) => {
                    needs = true;
                    true
                }
                IMG_SYM => self.img_sym(u, im, ix, ri, &mut rw).is_some(),
                IMG_TLS_KEY..=IMG_RESUME => true,
                _ => false,
            };
            if !ok {
                im.failed += 1;
                return Resolved::Lazy;
            }
        }
        // its identity, for this run's manifest: the exit names a slot only by bytes already
        // encoded (slot_bytes), and a prelinked slot is never looked up
        let bytes = im.keys[key as usize];
        self.cache().fnkey_bytes.entry(id).or_insert_with(|| Some(bytes.to_vec()));
        if needs { Resolved::NeedsStatics(id) } else { Resolved::Ready(id) }
    }

    /// Places the code of resolved slots `keep` (that still have no code) in one block of code
    /// memory, each 16-byte aligned (O3 code on a fetch line: jit::hot_align) without its unwind
    /// trailer, links it there in one pass and writes the block with one write.
    fn img_place(&mut self, u: &mut Unit, im: &mut Img, keep: Vec<(usize, u32)>) -> Vec<PrelinkedSlot> {
        let mut out = Vec::new();
        let mut layout = Vec::with_capacity(keep.len());
        let mut total = 0usize;
        for (si, id) in keep {
            if u.fns[id as usize].compiled || !im.seen.insert(id) {
                im.had_code += 1;
                continue;
            }
            let s = &im.slots[si];
            let n = s.code_n;
            let trailer = &im.blob[s.code.0 + n..s.code.0 + s.code.1];
            // The image stores the text length separately. Both frames must fit
            // its trailer region before this native O3 entry can be published.
            if s.tier & !super::TIER_PROVISIONAL == TIER_O3 && relax_backend::rir::split_unwind_region(trailer, n as u32).is_none() {
                im.failed += 1;
                continue;
            }
            layout.push((si, id, 0, n, trailer));
        }
        // the hot code together (GAPX6: x64 front-end stalls): the O3 slots first, in image order
        // (the order they first ran in), then the rest. The slots stay in image order in `out`
        // (install order feeds the next manifest's start order). RELAX_OPT=-hotimage: image order.
        let hot_first = !relax_backend::stats::opt_env_off("-hotimage");
        for pass in [true, false] {
            for e in layout.iter_mut() {
                let is_o3_tier = im.slots[e.0].tier & !super::TIER_PROVISIONAL == super::TIER_O3;
                if (hot_first && is_o3_tier != pass) || (!hot_first && !pass) {
                    continue;
                }
                // O3 code starts on a fetch line (jit::hot_align), the rest 16-aligned
                let a = if is_o3_tier { crate::jit::hot_align() as usize } else { 16 };
                e.2 = (total + a - 1) & !(a - 1);
                total = e.2 + e.3;
            }
        }
        if total == 0 {
            return out;
        }
        let at = u.code_block(total as u64);
        // copied and linked in place: one pass over the block
        let mut linked = vec![false; layout.len()];
        let live = u.prog.session.options.live;
        let mut guards: Vec<Vec<relax_backend::rir::Sym>> = vec![Vec::new(); if live { layout.len() } else { 0 }];
        // the image's symbols that are vtables: a slot naming one makes trait objects with it
        // (Unit::vtable_makers, what an impl's removal checks)
        let vt_starts: std::collections::HashSet<u64> = u.syms.vtable_objs().into_iter().map(|(a, _)| a).collect();
        let is_vt: Vec<bool> = if vt_starts.is_empty() { Vec::new() } else {
            im.sym_sym.iter().map(|s| s.flatten().is_some_and(|s| s.off == 0 && matches!(u.syms.kind(s.id), Some(SymKind::Data(_))) && vt_starts.contains(&u.syms.value(s)))).collect()
        };
        let mut makes: Vec<Vec<u64>> = vec![Vec::new(); if is_vt.is_empty() { 0 } else { layout.len() }];
        // what each slot's code references, as linked
        let mut refs: Vec<crate::jit::RefList> = (0..layout.len()).map(|_| Default::default()).collect();
        {
            let syms = &u.syms;
            let im = &*im;
            unsafe {
                crate::os::mem::fill_code(at, total, |buf| {
                    let mut rl: Vec<RelocAt> = Vec::new();
                    for (k, &(si, _, off, n, _)) in layout.iter().enumerate() {
                        let s = &im.slots[si];
                        buf[off..off + n].copy_from_slice(&im.blob[s.code.0..s.code.0 + n]);
                        rl.clear();
                        let mut ok = true;
                        for ri in (s.rel.0..s.rel.1).step_by(REL_SIZE) {
                            let Some((r_at, kind, t, ix)) = im.rel_at(ri) else {
                                ok = false;
                                break;
                            };
                            let target = match t {
                                IMG_SLOT | IMG_THUNK | IMG_CALL | IMG_BODY => im.slot_of(ix).map(|x| {
                                    refs[k].slot(x, t == IMG_THUNK);
                                    match t { IMG_SLOT => Reloc::Slot(x), IMG_CALL => Reloc::Call(x), IMG_BODY => Reloc::Body(x), _ => Reloc::Thunk(x) }
                                }),
                                IMG_SYM => im.fresh.get(&ri).copied().or_else(|| im.sym_sym.get(ix as usize).copied().flatten().flatten()).map(|s| {
                                    if live && (s.off == crate::jit::PATCH_FLAG_OFF || s.off == crate::jit::COPY_VER_OFF) {
                                        guards[k].push(s);
                                    }
                                    refs[k].sym(s.id, syms.kind(s.id));
                                    if is_vt.get(ix as usize).copied().unwrap_or(false) && !im.fresh.contains_key(&ri) {
                                        makes[k].push(syms.value(s));
                                    }
                                    Reloc::Sym(s)
                                }),
                                IMG_TLS_KEY => Some(Reloc::TlsKey),
                                IMG_TLS_SLOW => Some(Reloc::TlsSlow),
                                _ => Some(Reloc::Resume),
                            };
                            match target {
                                Some(target) if (r_at as usize) < n => rl.push(RelocAt { at: r_at, kind, target }),
                                _ => {
                                    ok = false;
                                    break;
                                }
                            }
                        }
                        linked[k] = ok && u.link_code(&mut buf[off..off + n], at + off as u64, &rl).is_ok();
                    }
                });
            }
        }
        let record_crates = im.rekeyed > 0 || (im.changed + im.failed) * 20 > im.slots.len() as u64;
        let crate_idx: Vec<Option<u32>> = if record_crates {
            let c = self.cache();
            im.crate_ident.iter().map(|id| c.crate_by_ident.get(id).copied()).collect()
        } else {
            Vec::new()
        };
        {
            let c = self.cache();
            c.linked.reserve(layout.len());
            c.linked_key.reserve(layout.len());
        }
        for (k, (((si, id, off, n, trailer), ok), refs)) in layout.into_iter().zip(linked).zip(refs).enumerate() {
            if !ok {
                // its bytes stay in the block, unreachable: no table word points there
                im.failed += 1;
                continue;
            }
            let files = self.img_files(u, im);
            let s = &im.slots[si];
            let (pcs, tier, inl, kept, entry, key, sum, gate) = (s.pc, s.tier, s.inl, s.kept, s.entry, s.key, s.sum, s.gate);
            let pc = crate::jit::PcMap::mapped(&im.bytes[pcs.0..pcs.1], files);
            let digest = crate::gate::decode(&im.bytes[gate.0..gate.1], id, &|i| im.flat[inl.0..inl.1].get(i as usize).and_then(|&k| im.slot_of(k)));
            let inlined: Vec<u32> = im.flat[inl.0..inl.1].iter().filter_map(|&k| im.slot_of(k)).collect();
            let kept: Vec<u32> = im.flat[kept.0..kept.1].iter().filter_map(|&k| im.slot_of(k)).collect();
            // the slots its hot sites call through their body words are reached with it
            let bypassed = (s.rel.0..s.rel.1).step_by(REL_SIZE).filter_map(|ri| im.rel_at(ri)).filter(|r| r.2 == IMG_BODY).filter_map(|r| im.slot_of(r.3));
            if !u.aux { crate::harness::reach::note(id, inlined.iter().copied().chain(bypassed)); }
            let kind = im.keys[key as usize].first().copied().and_then(KeyKind::of);
            for &a in makes.get(k).map_or(&[][..], |v| v.as_slice()) {
                u.note_vtable_maker(a, id);
            }
            let is_standin_o3 = tier == (TIER_O3 | super::TIER_PROVISIONAL);
            let c = self.cache();
            c.linked.insert(id);
            if is_standin_o3 {
                c.standin_o3_linked.insert(id);
            }
            // the entry it was linked from only while that entry is still the image's payload: a
            // replaced one (its crates as the image has them, the code here theirs) is not this
            // code -- image_entry must not take it as valid for the next image on this link, nor
            // linked_readers judge this code by its certificate
            if c.entry_sum(entry) == Some(sum) {
                c.linked_key.insert(id, entry);
                if record_crates && !c.slot_crates.contains_key(&id) {
                    let crates = im.flat[s.crates.0..s.crates.1].iter()
                        .map(|&ci| crate_idx.get(ci as usize).copied().flatten())
                        .collect::<Option<Vec<u32>>>();
                    if let Some(crates) = crates {
                        c.linked_crates.insert(id, crates);
                    }
                }
            }
            let verdict = if tier == TIER_O3 {
                TierVerdict::None
            } else if is_standin_o3 {
                // Provisional stand-in O3 keeps its call counter armed unless an earlier run
                // explicitly parked it, so hot calls still promote to full PGO O3.
                match c.tier_verdict_key(entry) {
                    TierVerdict::None => TierVerdict::Queued(0),
                    v => v,
                }
            } else {
                c.tier_verdict_key(entry)
            };
            let provisional = (!is_standin_o3 && tier & super::TIER_PROVISIONAL != 0).then(|| super::tier_level(tier));
            let level = tier & !super::TIER_PROVISIONAL;
            let refs = crate::jit::CodeRefs::new(refs);
            out.push(PrelinkedSlot { id, at: at + off as u64, len: n as u32, trailer, pc, inlined, kept, o3: tier == TIER_O3, guards: if live { std::mem::take(&mut guards[k]) } else { Vec::new() }, refs, o2: level == TIER_O2 || is_standin_o3, base: level == TIER_BASE, provisional, kind, verdict, digest });
        }
        out
    }

    /// Prelinks the startup image of the loaded manifest: makes the slots its keys name in one
    /// go and decodes their identities (`decode_identities`), resolves its symbols in this run (each once), places the code of every slot whose crates
    /// are unchanged, whose identities resolve and that has no code yet, and hands those slots to
    /// `install` (jit.rs) -- in two blocks: the slots that name no static first, then, once the
    /// statics are initialized (their initializers run code: it finds the first block
    /// installed), the rest. Returns the slots installed (on the owner thread).
    fn prelink(&mut self, u: &mut Unit, install: &mut dyn FnMut(&mut Unit, Vec<PrelinkedSlot>)) -> usize {
        let t0 = crate::jit::wall_ns();
        let Some((img, store)) = self.cache().image.as_ref().map(|i| (i.bytes(), i._store.clone())) else { return 0 };
        let parsed = {
            let c = self.cache();
            parse_image(img, store.clone(), |ident, fp| c.crate_by_ident.get(&ident).map_or(false, |&k| c.fp_now(k as usize) == Some(fp)))
        };
        let Some(mut im) = parsed else {
            self.cache().image_rewrite = true;
            return 0;
        };
        im.timed = self.cache().verbose;
        let t_parsed = crate::jit::wall_ns();
        // the slots that can be placed, and the keys they name
        let nk = im.keys.len();
        let mut need = vec![false; nk];
        let mut need_sym = vec![false; im.syms.len()];
        let mut live: Vec<bool> = (0..im.slots.len()).map(|si| self.img_live(&im, si, &mut need, &mut need_sym, true)).collect();
        // a slot naming a changed crate whose code entry is still this run's (its key and its
        // certificate as recorded: an edit reaches few of the slots naming its crate), once the
        // identities are decoded below -- and still the payload the image's code is: an entry
        // recorded again since (a slot its code inlined changed: its old entry was refused) has
        // a certificate that holds now, for other code than the image's
        let candidates: Vec<usize> = (0..im.slots.len()).filter(|&si| !live[si] && self.cache().entry_sum(im.slots[si].entry) == Some(im.slots[si].sum) && self.img_live(&im, si, &mut need, &mut need_sym, false)).collect();
        for &k in &im.thunks {
            need[k as usize] = true;
        }
        // keys this run has a slot for already (made before the prelink), found by their encoding
        for id in 0..u.fns.len() as u32 {
            if let Some(b) = self.cache().slot_bytes(u, id) {
                if let Some(k) = key_index(&im.keys, im.sorted, &b) {
                    im.slot[k] = id;
                }
            }
        }
        // the slots of the others, made in one go in image order
        let fresh: Vec<u32> = (0..nk as u32).filter(|&k| need[k as usize] && im.slot[k as usize] == NO_SLOT).collect();
        let first = u.new_slots(fresh.len());
        for (i, &k) in fresh.iter().enumerate() {
            im.slot[k as usize] = first + i as u32;
        }
        self.cache().image_ids = Some(ImageIds { _store: store, keys: im.keys.clone(), sorted: im.sorted, slot: im.slot.clone(), pending: fresh, first });
        self.decode_identities(u);
        if let Some(ids) = self.cache().image_ids.as_ref() {
            im.slot.copy_from_slice(&ids.slot);
        }
        if self.cache().verbose {
            let s = &self.cache().stats;
            let unchanged = (0..nk).filter(|&k| need[k] && im.slot[k] == NO_SLOT && im.key_ok[k]).count();
            eprintln!("relax cache: startup identities decoded: {} ({} duplicate, {} did not decode, {} of those naming only unchanged crates) in {:.1} ms",
                s.ids_decoded, s.ids_dup, s.ids_failed, unchanged, s.ids_ns as f64 / 1e6);
        }
        let t_check = crate::jit::wall_ns();
        for &si in &candidates {
            let (key, entry) = (im.slots[si].key, im.slots[si].entry);
            let Some(id) = im.slot_of(key) else { continue };
            if self.cache().slot_key(u, id) == Some(entry) && self.entry_cert_valid(u, entry) == Some(true) {
                live[si] = true;
                im.rekeyed += 1;
            }
        }
        im.t_check = crate::jit::wall_ns() - t_check;
        im.changed += live.iter().filter(|&&l| !l).count() as u64;
        // every slot the image names ran in the session that made it, and so did the callees its
        // code inlined: not never-run code for O3's walk before their first (lazy) install here
        for s in &im.slots {
            for k in std::iter::once(s.key).chain(im.flat[s.inl.0..s.inl.1].iter().copied()) {
                if let Some(&id) = im.slot.get(k as usize) {
                    if id != NO_SLOT && (id as usize) < u.fns.len() {
                        u.fns[id as usize].ran_before.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            }
        }
        let t_keys = crate::jit::wall_ns();
        let tagged = im.t_tag.iter().map(|e| e.0).sum::<u64>();
        self.place_data(u, &mut im, &need_sym);
        if im.timed {
            im.t_place = crate::jit::wall_ns() - t_keys;
            let inner = im.t_tag.iter().map(|e| e.0).sum::<u64>() - tagged;
            im.t_syms += im.t_place.saturating_sub(inner);
        }
        let (mut ready, mut later) = (Vec::with_capacity(im.slots.len()), Vec::new());
        for si in 0..im.slots.len() {
            if !live[si] {
                continue;
            }
            match self.img_resolve(u, &mut im, si, false) {
                Resolved::Ready(id) => ready.push((si, id)),
                Resolved::NeedsStatics(id) => later.push((si, id)),
                Resolved::Lazy => {}
            }
        }
        let first = self.img_place(u, &mut im, ready);
        let mut n = first.len();
        install(u, first);
        let mut ready = Vec::with_capacity(later.len());
        for (si, id) in later {
            match self.img_resolve(u, &mut im, si, true) {
                Resolved::Ready(id2) | Resolved::NeedsStatics(id2) if id2 == id => ready.push((si, id)),
                _ => {}
            }
        }
        let second = self.img_place(u, &mut im, ready);
        n += second.len();
        install(u, second);
        let c = self.cache();
        c.stats.prelink_parse_ns += t_parsed - t0;
        c.stats.prelink_keys_ns += (t_keys - t_parsed).saturating_sub(im.t_check);
        c.stats.prelink_syms_ns += im.t_syms;
        c.stats.prelinked += n as u64;
        c.stats.prelink_changed += im.changed;
        c.stats.prelink_rekeyed += im.rekeyed;
        c.stats.prelink_check_ns += im.t_check;
        c.stats.prelink_failed += im.failed;
        c.stats.prelink_had_code += im.had_code;
        super::warm_count::add(super::warm_count::IMG_PLACED, n as u64);
        super::warm_count::add(super::warm_count::IMG_STALE, im.changed);
        super::warm_count::add(super::warm_count::IMG_FAILED, im.failed);
        super::warm_count::add(super::warm_count::IMG_HAD_CODE, im.had_code);
        c.stats.prelink_ns += crate::jit::wall_ns() - t0;
        if im.timed && std::env::var_os("RELAX_BOOT_TRACE").is_some() {
            let tags: Vec<String> = im.t_tag.iter().enumerate().filter(|(_, e)| e.1 != 0).map(|(k, e)| format!("tag{}={}/{:.1}ms", k, e.1, e.0 as f64 / 1e6)).collect();
            eprintln!("relax cache: prelink symbols: place_data {:.1} ms (incl. its symbols), {} symbols in the image; resolved by tag: {}; thunks decoded (not image keys) {} in {:.1} ms",
                im.t_place as f64 / 1e6, im.syms.len(), tags.join(" "), super::THUNK_DECODED.load(std::sync::atomic::Ordering::Relaxed), super::THUNK_DECODE_NS.load(std::sync::atomic::Ordering::Relaxed) as f64 / 1e6);
        }
        // what decides whether the next manifest carries a fresh image (record_manifest)
        c.image_slots = im.slots.len().max(1);
        c.image_stale += (im.changed + im.failed) as usize;
        c.image_rekeyed += im.rekeyed as usize;
        n
    }

    /// The slot of the fn key encoded at `d` when it is a key of the startup image (`d` then
    /// moves past it): found by its bytes, decoded or not.
    /// A key still encoded is decoded first (a slot is never handed out undecoded); None when it
    /// does not decode.
    pub(super) fn image_slot_at(&mut self, u: &mut Unit, d: &mut D) -> Option<u32> {
        let ids = self.cache().image_ids.as_ref()?;
        let mut e = D { b: d.b, p: d.p };
        skip_fnkey(&mut e, 0, &mut no_atoms)?;
        let k = key_index(&ids.keys, ids.sorted, &d.b[d.p..e.p])?;
        let s = Some(ids.slot[k]).filter(|&s| s != NO_SLOT)?;
        if is_unnamed(u, s) {
            self.name_unnamed(u, s);
            self.cache().image_ids.as_ref()?.slot_of(&d.b[d.p..e.p])?;
        }
        d.p = e.p;
        Some(s)
    }

    /// Decodes the identities of the startup image's slots, in image order, before any code is
    /// linked to them. A key that does not decode leaves its slot unnamed (no lookup finds it,
    /// and the slots and data naming it stay lazy and build from source); a key an earlier slot
    /// has already leaves the image's slot a second slot of that function (it keeps its code;
    /// the map names the first).
    fn decode_identities(&mut self, u: &mut Unit) {
        let Some((first, n)) = self.cache().image_ids.as_ref().map(|ids| (ids.first, ids.pending.len() as u32)) else { return };
        for id in first..first + n {
            self.name_unnamed(u, id);
        }
    }
}

/// Whether slot `id`'s code stays out of the startup image: a sandboxed twin's identity and
/// symbols resolve only once its unit's sandbox is set up (a run-time module's load, a macro
/// world's confinement), after the image's prelink; it links lazily from its entry.
/// A constant-evaluation twin runs only while a constant is evaluated, never at the program's
/// start: it links from its entry when an initializer runs (jit.rs run_init_code).
fn not_in_image(u: &Unit, id: u32) -> bool {
    matches!(u.fns[id as usize].key, crate::jit::FnKey::Sandbox(_) | crate::jit::FnKey::Ctfe(_))
}

/// Whether slot `id` is a startup image slot whose identity is still encoded.
fn is_unnamed(u: &Unit, id: u32) -> bool {
    matches!(u.fns[id as usize].key, crate::jit::FnKey::Glue(crate::jit::GLUE_UNNAMED, _))
}

impl Linker {
    /// Decodes image key `k` (bytes `b`) and names its slot `id` with it: Some(false) when the
    /// key was another slot's already (name_slot), None when it does not decode (no lookup
    /// finds the slot then).
    fn name_image_slot(&mut self, u: &mut Unit, k: usize, id: u32, b: &'static [u8]) -> Option<bool> {
        match self.dec_fnkey(u, &mut D { b, p: 0 }, 0) {
            Some(key) => Some(u.name_slot(id, key)),
            None => {
                if let Some(ids) = self.cache().image_ids.as_mut() {
                    ids.slot[k] = NO_SLOT;
                }
                None
            }
        }
    }

    /// Slot `id`'s identity, if it is a startup image slot whose key is still encoded: decoded
    /// now. On the owner thread.
    fn name_unnamed(&mut self, u: &mut Unit, id: u32) {
        if !is_unnamed(u, id) {
            return;
        }
        let Some((k, b)) = self.cache().image_ids.as_ref().and_then(|ids| {
            let i = id.checked_sub(ids.first)? as usize;
            let k = *ids.pending.get(i)? as usize;
            // (a key that did not decode is not tried again)
            (ids.slot[k] == id).then(|| (k, ids.keys[k]))
        }) else { return };
        let t0 = crate::jit::wall_ns();
        let r = self.name_image_slot(u, k, id, b);
        let c = self.cache();
        c.stats.ids_decoded += 1;
        c.stats.ids_dup += (r == Some(false)) as u64;
        c.stats.ids_failed += r.is_none() as u64;
        c.stats.ids_ns += crate::jit::wall_ns() - t0;
    }

}

/// Prelinks the startup image (see `Linker::prelink`); the caller is on the owner thread.
pub(crate) unsafe fn prelink_unit(up: *mut Unit, install: &mut dyn FnMut(&mut Unit, Vec<PrelinkedSlot>)) -> usize {
    let Some(cache) = (&*up).cache.as_ref().map(|c| c.get()) else { return 0 };
    Linker::new(cache).prelink(&mut *up, install)
}

#[cfg(test)]
impl super::Cache {
    pub(crate) fn corrupt_recorded_part(&mut self, u: &Unit, id: u32) {
        let key = self.slot_key(u, id).expect("the split host has a cache key");
        let (pack, _) = self.index_at(key).expect("the split host was recorded on disk");
        let store = &self.stores[pack as usize];
        let (kind, entry) = store.get_payload_checked(key).expect("intact entry before corruption");
        let mut d = D { b: &entry, p: 0 };
        d.u32().unwrap();
        d.str().unwrap();
        skip_build_inputs(&mut d).unwrap();
        let code = d.bytes().unwrap();
        assert!(relax_backend::rir::split_unwind_info(code).part.is_some(), "the recorded O3 body has a part");

        let image = self.image.as_ref().expect("the split host has a mapped image");
        let im = parse_image(image.bytes(), image._store.clone(), |_, _| true).unwrap();
        let slot = im.slots.iter().find(|s| s.entry == key).expect("the image contains the split host");
        let manifest_key = self.manifest_key(self.manifest_root.unwrap()).unwrap();
        let (manifest_kind, manifest) = image._store.get_mapped_checked(manifest_key).unwrap();
        let at = im.blob.as_ptr() as usize - manifest.as_ptr() as usize + slot.code.0;
        let end = at + slot.code.1;
        assert_eq!(&manifest[at..end], code, "the image holds the same recorded host and part");

        // P may not start at the host entry. Keep both store checksums valid so
        // prelink and the subsequent disk lookup each exercise trailer validation.
        for (path, key, kind, bytes, end) in [
            (&store.path, key, kind, entry.as_ref(), d.p),
            (&image._store.path, manifest_key, manifest_kind, manifest, end),
        ] {
            let mut payload = bytes.to_vec();
            payload[end - 8..end - 4].fill(0);
            crate::store::append(path, vec![NewEntry { key, kind, payload }], false).unwrap();
        }
    }

    /// The symbols slot `id`'s code names in the startup image, each linked as the prelink
    /// links it (img_sym; None: it did not link). None: the image has no such slot.
    pub(super) fn image_slot_syms(&mut self, u: &mut Unit, id: u32) -> Option<Vec<Option<relax_backend::rir::Sym>>> {
        let (img, store) = self.image.as_ref().map(|i| (i.bytes(), i._store.clone()))?;
        let mut im = {
            let c = &*self;
            parse_image(img, store, |ident, fp| c.crate_by_ident.get(&ident).map_or(false, |&k| c.fp_now(k as usize) == Some(fp)))?
        };
        let want = self.slot_bytes(u, id)?;
        let rel = im.slots.iter().find(|s| im.keys[s.key as usize] == &want[..])?.rel;
        let mut linker = unsafe { Linker::new(self) };
        let mut rw = Vec::new();
        let mut out = Vec::new();
        for ri in (rel.0..rel.1).step_by(REL_SIZE) {
            let (_, _, t, ix) = im.rel_at(ri)?;
            if t == IMG_SYM {
                out.push(linker.img_sym(u, &mut im, ix, ri, &mut rw));
            }
        }
        Some(out)
    }

    /// The digests of the image slot, with its context keys mapped to this run's slots.
    pub(super) fn image_digest(&mut self, u: &Unit, id: u32) -> Option<std::sync::Arc<crate::gate::CodeDigest>> {
        let (img, store) = self.image.as_ref().map(|i| (i.bytes(), i._store.clone()))?;
        let im = {
            let c = &*self;
            parse_image(img, store, |ident, fp| c.crate_by_ident.get(&ident).map_or(false, |&k| c.fp_now(k as usize) == Some(fp)))?
        };
        let want = self.slot_bytes(u, id)?;
        let s = im.slots.iter().find(|s| im.keys[s.key as usize] == &want[..])?;
        let slots: Vec<Option<u32>> = im.flat[s.inl.0..s.inl.1]
            .iter()
            .map(|&k| (0..u.fns.len() as u32).find(|&x| self.slot_bytes(u, x).as_deref() == Some(im.keys[k as usize])))
            .collect();
        crate::gate::decode(&im.bytes[s.gate.0..s.gate.1], id, &|i| slots.get(i as usize).copied().flatten())
    }
}

#[cfg(test)]
mod bounds_tests {
    use super::{data_align_ok, drel_in_object};

    #[test]
    fn image_alignment_and_data_relocations_are_bounded() {
        assert!(data_align_ok(1) && data_align_ok(8) && data_align_ok(4096));
        assert!(!data_align_ok(0) && !data_align_ok(3) && !data_align_ok(8192) && !data_align_ok(1 << 63));
        assert!(drel_in_object(0, 8) && drel_in_object(8, 16));
        assert!(!drel_in_object(1, 8) && !drel_in_object(9, 16) && !drel_in_object(usize::MAX - 3, usize::MAX));
    }
}
