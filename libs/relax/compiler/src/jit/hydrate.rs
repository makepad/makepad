//! Publication of the compiler front end to a running code-only unit.

use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HydrateState {
    Ready = 0,
    Deferred = 1,
    Hydrating = 2,
    Failed = 3,
}

impl HydrateState {
    pub(crate) fn from_byte(state: u8) -> Self {
        match state {
            0 => Self::Ready,
            1 => Self::Deferred,
            2 => Self::Hydrating,
            _ => Self::Failed,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct HydrateSnapshot {
    pub state: HydrateState,
    pub permille: u16,
    pub urgent: bool,
    pub label_len: u8,
    pub label: [u8; 48],
}

#[derive(Default)]
pub struct SnapStaticBind {
    pub unbound_sym: Option<u32>,
    pub def_enc_tail: (usize, usize),
    pub def_enc_owned: Vec<u8>,
    pub live_buf: u64,
    pub size: u64,
    pub initial_addr: Option<u64>,
}

#[derive(Default)]
pub struct SnapTlsBind {
    pub unbound_sym: Option<u32>,
    pub def_enc_tail: (usize, usize),
    pub def_enc_owned: Vec<u8>,
    pub value: u64,
    pub fixed: bool,
    pub init: Option<u32>,
}

#[derive(Default)]
pub struct SnapForeignBind {
    pub sym_id: u32,
    pub def_enc_tail: (usize, usize),
    pub def_enc_owned: Vec<u8>,
}

pub struct SnapSlotTier {
    pub slot_id: u32,
    pub entry_key: u128,
    pub entry_sum: u64,
    pub tier: u8,
    pub ran_before: bool,
}

/// Ranges are (offset, length) relative to the beginning of the tail.
#[derive(Default)]
pub struct SnapshotBindings {
    pub tail_bytes: Option<Arc<crate::pack::Bytes>>,
    pub tail_off: usize,
    pub tail_crc32: u32,
    pub key_offs_range: (usize, usize),
    pub key_arena_range: (usize, usize),
    pub site_paths: crate::fxhash::HashMap<u32,String>,
    pub pc_files: Option<(Arc<super::PcFiles>,Vec<String>)>,
    pub reload_tail_range: (usize, usize),
    pub ro_addrs: Vec<u64>,
    pub resolved_snap_syms: Vec<u32>,
    pub owned_keys: Vec<Vec<u8>>,
    pub statics: Vec<SnapStaticBind>,
    pub tls_places: Vec<SnapTlsBind>,
    pub foreign_syms: Vec<SnapForeignBind>,
    pub data_addrs: Vec<(u128, u64)>,
    pub const_copies: Vec<(u128, u64)>,
    pub slot_tiers: Vec<SnapSlotTier>,
    pub(crate) aliases: Vec<crate::cache::code_snap::AliasRecord>,
    pub(crate) alias_crates: Vec<u128>,
    pub total_slots: u32,
}

impl SnapshotBindings {
    pub(crate) fn tail_range(&self, (offset, len): (usize, usize)) -> Option<std::ops::Range<usize>> {
        let start = self.tail_off.checked_add(offset)?;
        let end = start.checked_add(len)?;
        (end <= self.tail_bytes.as_ref()?.len()).then_some(start..end)
    }

    pub(super) fn verify_tail(&self) -> Result<(), String> {
        if let Some(bytes) = &self.tail_bytes {
            let tail = bytes.get(self.tail_off..).ok_or("snapshot tail offset outside mapping")?;
            if relax_base::inflate::crc32(tail) != self.tail_crc32 {
                return Err("snapshot tail checksum mismatch".into());
            }
        }
        Ok(())
    }

    pub(super) fn def_bytes<'a>(&'a self, range: (usize, usize), owned: &'a [u8]) -> Option<&'a [u8]> {
        if !owned.is_empty() { return Some(owned); }
        self.tail_bytes.as_ref()?.get(self.tail_range(range)?)
    }
}

pub struct HydrateGate {
    state: AtomicU8,
    permille: AtomicU16,
    urgent: AtomicBool,
    label: Mutex<(u8, [u8; 48])>,
    on_worker_start: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    on_urgent: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    // Serializes transitions, HUD publication and the condition-variable predicate.
    mu: Mutex<Option<String>>,
    cv: Condvar,
    bindings: Mutex<Option<Box<SnapshotBindings>>>,
}

impl HydrateGate {
    fn new(state: HydrateState) -> Self {
        Self {
            state: AtomicU8::new(state as u8),
            permille: AtomicU16::new(0),
            urgent: AtomicBool::new(false),
            label: Mutex::new((0, [0; 48])),
            on_worker_start: Mutex::new(None),
            on_urgent: Mutex::new(None),
            mu: Mutex::new(None),
            cv: Condvar::new(),
            bindings: Mutex::new(None),
        }
    }

    pub fn ready() -> Self { Self::new(HydrateState::Ready) }

    pub fn deferred() -> Self {
        let gate = Self::new(HydrateState::Deferred);
        gate.publish();
        gate
    }

    #[inline]
    pub fn is_ready(&self) -> bool {
        self.state.load(Ordering::Acquire) == HydrateState::Ready as u8
    }

    pub fn state(&self) -> HydrateState {
        HydrateState::from_byte(self.state.load(Ordering::Acquire))
    }

    pub fn is_urgent(&self) -> bool { self.urgent.load(Ordering::Acquire) }

    fn snapshot_locked(&self) -> HydrateSnapshot {
        let (label_len, label) = *self.label.lock().unwrap_or_else(|e| e.into_inner());
        HydrateSnapshot { state: self.state(), permille: self.permille.load(Ordering::Relaxed),
            urgent: self.urgent.load(Ordering::Relaxed), label_len, label }
    }

    pub fn snapshot(&self) -> HydrateSnapshot {
        let _guard = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        self.snapshot_locked()
    }

    fn publish(&self) { crate::postframe::publish_hydrate(self.snapshot_locked()); }

    pub fn set_bindings(&self, bindings: Box<SnapshotBindings>) {
        *self.bindings.lock().unwrap_or_else(|e| e.into_inner()) = Some(bindings);
    }

    pub fn take_bindings(&self) -> Option<Box<SnapshotBindings>> {
        self.bindings.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    pub fn set_on_worker_start(&self, hook: Arc<dyn Fn() + Send + Sync>) {
        *self.on_worker_start.lock().unwrap_or_else(|e| e.into_inner()) = Some(hook);
    }

    pub(crate) fn worker_hook(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        if self.is_ready() { return None; }
        self.on_worker_start.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn set_on_urgent(&self, hook: Box<dyn Fn() + Send + Sync>) {
        let mut saved = self.on_urgent.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(self.state(), HydrateState::Ready | HydrateState::Failed) { return; }
        if self.urgent.load(Ordering::Acquire) {
            drop(saved);
            hook();
        } else {
            *saved = Some(hook);
        }
    }

    pub fn set_progress(&self, permille: u16, text: &str) {
        let _guard = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(self.state(), HydrateState::Failed | HydrateState::Ready) { return; }
        let mut n = text.len().min(48);
        while !text.is_char_boundary(n) { n -= 1; }
        let mut label = [0; 48];
        label[..n].copy_from_slice(&text.as_bytes()[..n]);
        *self.label.lock().unwrap_or_else(|e| e.into_inner()) = (n as u8, label);
        self.permille.store(permille.min(1000), Ordering::Relaxed);
        self.state.store(HydrateState::Hydrating as u8, Ordering::Release);
        self.publish();
    }

    pub fn mark_ready(&self) {
        let guard = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        if self.state() == HydrateState::Failed { return; }
        self.permille.store(1000, Ordering::Relaxed);
        self.state.store(HydrateState::Ready as u8, Ordering::Release);
        self.publish();
        self.cv.notify_all();
        drop(guard);
        let hook = self.on_urgent.lock().unwrap_or_else(|e| e.into_inner()).take();
        drop(hook);
    }

    pub fn mark_failed(&self, message: String) {
        let mut error = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(self.state(), HydrateState::Ready | HydrateState::Failed) { return; }
        *error = Some(message);
        self.state.store(HydrateState::Failed as u8, Ordering::Release);
        self.publish();
        self.cv.notify_all();
        drop(error);
        let hook = self.on_urgent.lock().unwrap_or_else(|e| e.into_inner()).take();
        drop(hook);
    }

    pub fn failure_message(&self) -> Option<String> {
        self.mu.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(super) fn wait(&self, shutdown: impl Fn() -> bool) -> Result<(), String> {
        let mut error = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if shutdown() { return Err("hydration unavailable during shutdown".into()); }
            match self.state() {
                HydrateState::Ready => return Ok(()),
                HydrateState::Failed => return Err(error.clone().unwrap_or_else(|| "hydration failed".into())),
                _ => error = self.cv.wait_timeout(error, Duration::from_millis(50)).unwrap_or_else(|e| e.into_inner()).0,
            }
        }
    }

    pub fn wait_ready_for_compile(&self, main: bool, shutdown: impl Fn() -> bool) -> Result<(), String> {
        let guard = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(self.state(), HydrateState::Ready | HydrateState::Failed) || shutdown() {
            drop(guard);
            return self.wait(shutdown);
        }
        let first = !self.urgent.swap(true, Ordering::AcqRel);
        if first { self.publish(); }
        let snap = self.snapshot_locked();
        drop(guard);
        struct UiWait;
        impl Drop for UiWait { fn drop(&mut self) { crate::postframe::ui_wait_end(); } }
        let _ui = main.then(|| {
            crate::postframe::ui_wait_begin();
            let wait = UiWait;
            let text = std::str::from_utf8(&snap.label[..snap.label_len as usize]).unwrap_or("");
            (wait, crate::postframe::ActiveLabelGuard::enter(3, if text.is_empty() { "Loading JIT" } else { text }))
        });
        if first {
            let hook = self.on_urgent.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(hook) = hook { hook(); }
        }
        self.wait(shutdown)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::tests::{open_test_cache, slot, snapshot_def, snapshot_dir, unit_over};
    use crate::gate::Ids;
    use crate::jit::{FnKey, SlotWord, Unit};
    use crate::program::Program;
    use crate::tcx::Tcx;

    #[test]
    fn hydration_failure_wakes_cold_miss_and_unwinds_to_live_caller() {
        isolated_test!(hydration_failure_wakes_cold_miss_and_unwinds_to_live_caller);
        let session = Arc::new(crate::Session::default());
        let mut u = Unit::new_code_only(&session, false);
        let slot = u.new_slots(1);
        let entry = u.entry(slot);
        let up = &mut *u as *mut Unit as usize;
        // An owner-side miss cannot wait for an attach request on the same thread.
        let stub = crate::owner::call(crate::owner::Class::Program, || super::super::rt_compile_in(up, slot.into()));
        assert_ne!(stub, 0);
        assert_eq!(stub, u.hydrate_fail_stub);

        let db = std::env::temp_dir().join(format!("relax-hydration-failure-{}", std::process::id()));
        let cache = open_test_cache(&u, &db);
        u.hydrate.set_bindings(Box::new(SnapshotBindings {
            statics: vec![SnapStaticBind { def_enc_owned: vec![0], ..Default::default() }],
            // A valid key for drop glue of bool. Only the static identity is damaged.
            owned_keys: vec![vec![crate::cache::KeyKind::Glue as u8, crate::jit::GLUE_DROP as u8, 1]],
            total_slots: 1, ..Default::default()
        }));
        u.hydrate.set_progress(625, "Restoring statics");
        static UI_WOKEN: AtomicBool = AtomicBool::new(false);
        crate::postframe::on_ui_wait(|| UI_WOKEN.store(true, Ordering::Release));
        let (tx, rx) = std::sync::mpsc::channel();
        u.hydrate.set_on_urgent(Box::new(move || tx.send(()).unwrap()));
        let caller = std::thread::spawn(move || {
            crate::jit::MAIN_TID.store(crate::jit::current_thread_id(), Ordering::Relaxed);
            unsafe { crate::jit::call_jit(up as *mut Unit, entry, 0) }.unwrap_err()
        });
        rx.recv_timeout(Duration::from_secs(5)).expect("cold caller did not wake the hydrator");
        assert!(UI_WOKEN.load(Ordering::Acquire), "cold UI miss did not wake the HUD before first present");
        let hud = crate::postframe::hydrate_status().unwrap();
        assert_eq!((hud.state, hud.permille, hud.urgent), (HydrateState::Hydrating, 625, true));
        assert_eq!(&hud.label[..hud.label_len as usize], b"Restoring statics");
        let err = unsafe { Unit::attach_hydrated_front(up as *mut Unit, Program::new(&session), Tcx::new(), 0, vec![], cache) }.unwrap_err();
        assert!(err.contains("static 0"));
        let panic = caller.join().unwrap();
        assert_eq!((panic.kind.as_str(), panic.message), ("panic", err));
        assert_eq!(crate::postframe::hydrate_status().unwrap().state, HydrateState::Failed);
        std::fs::remove_dir_all(db).unwrap();
    }

    #[test]
    fn hydration_preserves_live_slots_storage_and_store_provenance() {
        isolated_test!(hydration_preserves_live_slots_storage_and_store_provenance);
        let dir = snapshot_dir("hydrate", "#![no_std] pub static VALUE: u64 = 7; pub fn one() {} pub fn two() {}");
        let (mut front, crates) = unit_over(&dir, &[("app", &[])]);
        let root = crates["app"];
        let session = front.session.clone();
        let db = dir.join("db");
        let mut writer = open_test_cache(&front, &db);
        let mut tail = vec![0; 12]; // three u32 key offsets
        let mut tiers = Vec::new();
        for (i, name) in ["one", "two"].into_iter().enumerate() {
            let id = slot(&front, root, name);
            let bytes = writer.slot_bytes_from(&front, id).1.unwrap();
            writer.record(&front, id, &[0; 8], &[], &[]);
            tail.extend_from_slice(&bytes);
            let end = (tail.len() - 12) as u32;
            tail[4 * i + 4..4 * i + 8].copy_from_slice(&end.to_le_bytes());
            tiers.push(SnapSlotTier { slot_id: i as u32, entry_key: writer.inspect_key(&front, id).unwrap(),
                entry_sum: 0, tier: 0, ran_before: i == 0 });
        }
        writer.flush().unwrap();
        let cache = open_test_cache(&front, &db);
        for t in &mut tiers {
            let sum = cache.entry_sum(t.entry_key).unwrap();
            t.entry_sum = if t.slot_id == 0 { sum } else { sum ^ 1 };
        }

        let mut u = Unit::new_code_only(&session, false);
        assert_eq!(u.new_slots(2), 0);
        let value = snapshot_def(&front, root, "VALUE");
        let def_enc = writer.enc_def_bytes(&front, value).unwrap();
        let defs_off = tail.len();
        tail.extend_from_slice(&def_enc);
        let path = dir.join("tail");
        let mut file = vec![0; 8];
        file.extend_from_slice(&tail);
        std::fs::write(&path, file).unwrap();
        let buf = u.rw_data(8, 8);
        let tls = u.tls_alloc(8, 8) as u64;
        let foreign = u.syms.intern(crate::syms::SymKind::Foreign("one".into()), 0);
        u.hydrate.set_bindings(Box::new(SnapshotBindings {
            tail_bytes: Some(Arc::new(crate::pack::Bytes::map(&path).unwrap())), tail_off: 8,
            tail_crc32: relax_base::inflate::crc32(&tail), key_offs_range: (0, 12), key_arena_range: (12, defs_off - 12),
            statics: vec![SnapStaticBind { def_enc_tail: (defs_off, def_enc.len()), live_buf: buf, size: 8, ..Default::default() }],
            tls_places: vec![SnapTlsBind { def_enc_owned: def_enc, value: tls, init: Some(8), ..Default::default() }],
            foreign_syms: vec![SnapForeignBind { sym_id: foreign.id,
                def_enc_owned: writer.enc_def_bytes(&front, snapshot_def(&front, root, "one")).unwrap(), ..Default::default() }],
            slot_tiers: tiers, total_slots: 2, ..Default::default()
        }));
        u.fns[0].name = "published fault name".into();
        u.fns[0].compiled = true;
        let name_ptr = u.fns[0].name.as_ptr();
        let code = u.fns[0].code;
        let word = SlotWord::of(&u.slots, 0).load(Ordering::Acquire);
        let prog = std::mem::replace(&mut front.prog, Program::new(&session));
        let tcx = std::mem::replace(&mut front.tcx, Tcx::new());
        unsafe { Unit::attach_hydrated_front(&mut *u, prog, tcx, 0, vec![], cache) }.unwrap();
        assert!(u.hydrate.is_ready());
        assert!(crate::postframe::hydrate_status().is_none());
        assert_eq!((u.fns[0].name.as_ptr(), u.fns[0].code, u.fns[0].compiled), (name_ptr, code, true));
        assert_eq!(SlotWord::of(&u.slots, 0).load(Ordering::Acquire), word);
        assert_eq!(u.start_order, [0, 1]);
        let mut cache = u.cache.take().unwrap();
        for (i, name) in ["one", "two"].into_iter().enumerate() {
            let id = i as u32;
            let key = FnKey::Inst(snapshot_def(&u, root, name), vec![]);
            assert_eq!(u.fn_map.get(&key), Some(id));
            assert_eq!(u.published_slot_key(id), Some(key));
            assert!(cache.is_linked(id));
            assert_eq!(cache.linked_from_own_entry(&u, id), i == 0, "only the matching .rcs payload certifies this body");
            assert_eq!(u.fns[i].ran_before.load(Ordering::Relaxed), i == 0);
        }
        let sym = u.static_sym(value);
        assert_eq!(u.syms.addr(sym), buf);
        assert_eq!(u.front.consts.get(&(value, vec![])), Some(buf));
        let place = u.front.tls.get(&value).unwrap();
        assert_eq!(u.tls_places[&value], place);
        assert_eq!((u.syms.value(place.sym), place.init), (tls, Some(8)));
        assert_eq!(u.syms.foreign_defs.lock().unwrap()[&foreign.id], snapshot_def(&u, root, "one"));
        drop((u, front, cache, writer));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
