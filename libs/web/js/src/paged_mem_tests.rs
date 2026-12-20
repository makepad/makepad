//! DOD-10B-a: 24-byte strings whose ropes become flat at the sweep, paged
//! object and string arenas that free emptied middle pages, an atom table
//! that gives a key spike back, and the embedder accessors on `Vm`.

use crate::dod_mem_tests::check_heap;
use crate::gc::{ROPE_NODE_BYTES, STRING_BYTES};
use crate::js_string::JsString;
use crate::object::{HostClassId, TypedArrayKind};
use crate::paged_arena::{PagedArena, PAGE_SHIFT, PAGE_SIZE};
use crate::{JsBudget, JsRuntime, JsValue, ObjId};
use std::mem::size_of;

fn eval(rt: &mut JsRuntime, src: &str) -> JsValue {
    rt.eval(src, "paged.js").unwrap_or_else(|e| panic!("JS error: {}", rt.describe_exception(&e)))
}

fn eval_string(rt: &mut JsRuntime, src: &str) -> String {
    let v = eval(rt, src);
    rt.to_rust_string(v).unwrap()
}

fn str_slot<'a>(rt: &'a mut JsRuntime, global: &str) -> &'a JsString {
    let id = eval(rt, global).as_str_id().expect("a heap string");
    rt.vm.heap.str_entry(id)
}

fn obj(rt: &mut JsRuntime, src: &str) -> ObjId {
    eval(rt, src).as_obj().expect("an object")
}

#[test]
fn js_string_is_24_bytes_and_ropes_promote_on_sweep() {
    let rope_node = size_of::<crate::js_string::RopeNode>();
    let sizes = (size_of::<JsString>(), STRING_BYTES, rope_node, ROPE_NODE_BYTES);
    if cfg!(target_pointer_width = "64") {
        assert_eq!(sizes, (24, 24, 24, 32), "string slot and rope node sizes");
    } else {
        assert!(sizes.0 <= 16 && sizes.1 <= 16, "a 32-bit string slot is at most 16 bytes: {sizes:?}");
    }
    eprintln!(
        "sizes: JsString {} Option<JsString> {STRING_BYTES} RopeNode {rope_node} Option<RopeNode> {ROPE_NODE_BYTES} Option<JsObject> {} FunctionBytecode {}",
        size_of::<JsString>(),
        crate::gc::OBJECT_BYTES,
        size_of::<crate::bytecode::FunctionBytecode>()
    );
    let mut rt = JsRuntime::new();
    // `s`: 10,000 ropes over a 32-byte piece, read (flattened) once; `t`: 199
    // nodes never read. Every concatenation of 32 bytes or more is a rope.
    let piece = "abcdefghijklmnopqrstuvwxyz012345";
    let ropes0 = rt.vm.heap.ropes.live_count();
    eval(
        &mut rt,
        &format!(
            "var s = ''; for (let i = 0; i <= 10000; i++) s += '{piece}';
             var t = ''; for (let i = 0; i < 100; i++) t += 'ABCDEFGHIJKLMNOPQRSTUVWXYZ' + (i % 10) + '!!!!!';
             s.indexOf('5a') + ':' + t.length"
        ),
    );
    assert!(rt.vm.heap.ropes.live_count() >= ropes0 + 10_099, "every long concatenation made a rope node");
    let JsString::Rope { rope_idx, .. } = *str_slot(&mut rt, "s") else { panic!("s is a rope before the sweep") };
    assert!(rt.vm.heap.ropes.get_live(rope_idx).flat.get().is_some(), "indexOf flattened s");
    assert!(matches!(str_slot(&mut rt, "t"), JsString::Rope { .. }), "t was never read");

    rt.collect_garbage(None);
    check_heap(&rt.vm.heap);
    let (live_nodes, has_ropes) = (rt.vm.heap.ropes.live_count(), rt.vm.heap.has_ropes);
    assert!((199..300).contains(&live_nodes) && has_ropes, "only t's 199 unflattened rope nodes live on ({live_nodes})");
    assert_eq!(rt.vm.heap.ropes.resident_pages(), 1, "s's 10,000 dead nodes gave their pages back");
    assert!(matches!(str_slot(&mut rt, "s"), JsString::Flat { .. }), "the flattened rope s became flat in place");

    // t's halves were traced and kept: it flattens correctly after the sweep.
    let expected_t: String = (0..100).map(|i| format!("ABCDEFGHIJKLMNOPQRSTUVWXYZ{}!!!!!", i % 10)).collect();
    assert_eq!(eval_string(&mut rt, "t"), expected_t);
    rt.collect_garbage(None);
    check_heap(&rt.vm.heap);
    assert!(matches!(str_slot(&mut rt, "t"), JsString::Flat { .. }), "t became flat at the next sweep");
    let heap = &rt.vm.heap;
    assert_eq!((heap.ropes.live_count(), heap.ropes.resident_pages(), heap.ropes.page_count()), (0, 0, 0), "no rope node left");
    assert!(!heap.has_ropes, "no live rope");
    let s_len = 32 * 10_001;
    assert_eq!(eval_string(&mut rt, "s.length + ':' + s.slice(-7) + ':' + (s === t)"), format!("{s_len}:z012345:false"));
}

#[test]
fn rope_edges_survive_minor_gc_until_flat_text_is_promoted() {
    let mut rt = JsRuntime::new();
    let heap = &mut rt.vm.heap;
    let left = heap.alloc_str("0123456789abcdef");
    let right = heap.alloc_str("fedcba9876543210");
    let rope = heap.alloc_rope(left, right, 32, 32, true, 0);
    #[cfg(target_pointer_width = "64")]
    assert!(matches!(*heap.str_entry(rope), JsString::Rope { children, .. } if children == [left, right]));
    rt.set_global("rope", JsValue::from_str_id(rope));
    rt.vm.heap.stress_minor_gc(true);
    rt.collect_garbage(None);
    assert!(!rt.vm.heap.any_rope_flattened.get());
    assert!(rt.capture_template().is_some());
    assert!(rt.vm.heap.any_rope_flattened.get());
    assert_eq!(rt.vm.heap.str(rope), "0123456789abcdeffedcba9876543210");
    let before = rt.vm.heap.minor_gc_runs();
    rt.collect_garbage(None);
    assert_eq!(rt.vm.heap.minor_gc_runs(), before + 1);
    assert!(rt.vm.heap.any_rope_flattened.get());
    rt.vm.heap.stress_minor_gc(false);
    rt.collect_garbage(None);
    let heap = &rt.vm.heap;
    assert!(!heap.any_rope_flattened.get());
    assert!(matches!(heap.str_entry(rope), JsString::Flat { .. }));
    assert!(!heap.strings.is_live(left.0) && !heap.strings.is_live(right.0));
    check_heap(heap);
}

#[test]
fn numeric_array_tracing_follows_writes_and_mutable_views() {
    let mut rt = JsRuntime::new();
    let row = rt.vm.new_array(vec![JsValue::ZERO; 10]);
    rt.set_global("row", JsValue::from_obj(row));
    assert!(rt.vm.array_push_dense(row, JsValue::TRUE));
    eval(&mut rt, "for (var i = 0; i < 10; ++i) row[i] = i");
    assert!(!rt.vm.heap.array(row).unwrap().has_gc_refs);
    let template = rt.capture_template().unwrap();
    let mut clone = JsRuntime::from_template(&template, rt.budget());
    assert!(!clone.vm.heap.array(row).unwrap().has_gc_refs);
    assert!(clone.vm.jit_dense_storage_mut(JsValue::from_obj(row)).is_some());
    assert!(clone.vm.heap.array(row).unwrap().has_gc_refs);
    assert!(!rt.vm.heap.array(row).unwrap().has_gc_refs);
    eval(&mut rt, "row[3] = { n: 9 }");
    assert!(rt.vm.heap.array(row).unwrap().has_gc_refs);
    rt.collect_garbage(None);
    assert_eq!(eval(&mut rt, "row[3].n").as_int(), Some(9));
    let child = clone.vm.new_object();
    let data = clone.vm.new_array(vec![JsValue::from_obj(child)]);
    assert!(clone.vm.heap.array(data).unwrap().has_gc_refs);
    clone.vm.dense_elements_mut(row).unwrap()[4] = JsValue::from_obj(data);
    clone.collect_garbage(None);
    assert!(clone.vm.heap.is_live_obj(child));
}

#[test]
fn reserved_headers_charge_only_published_objects_and_return_the_tail() {
    use crate::gc::OBJECT_BYTES;
    use crate::object_data::ARRAY_DATA_BYTES;

    let mut rt = JsRuntime::new();
    let vm = &mut rt.vm;
    vm.new_array(Vec::new());
    while vm.heap.objects.resident_slots() - vm.heap.objects.live_count() < 2 { vm.new_object(); }
    let (live, bytes) = (vm.heap.objects.live_count(), vm.heap.allocated_bytes);
    let threshold = vm.heap.next_gc_threshold;
    let mut free = crate::jit::JitFreeList::default();
    vm.heap.next_gc_threshold = bytes + OBJECT_BYTES;
    free.refill(vm);
    assert_eq!(vm.heap.objects.live_count(), live, "a reservation cannot reach the GC threshold");
    vm.heap.next_gc_threshold += 1;
    free.refill(vm);
    assert_eq!(vm.heap.objects.live_count(), live + 1);
    assert_eq!(vm.heap.allocated_bytes, bytes);
    vm.heap.next_gc_threshold = threshold;
    free.check_budget(vm);
    let id = free.array(vm, std::iter::once(JsValue::ZERO).collect());
    free.refill(vm);
    assert!(vm.heap.objects.live_count() > live + 1);
    free.check_budget(vm);
    free.release(vm);
    assert_eq!(vm.heap.objects.live_count(), live + 1);
    assert_eq!(vm.heap.allocated_bytes, bytes + OBJECT_BYTES + ARRAY_DATA_BYTES + size_of::<JsValue>());
    rt.set_global("kept", JsValue::from_obj(id));
    rt.collect_garbage(None);
    check_heap(&rt.vm.heap);
    assert_eq!(rt.vm.dense_elements(id).unwrap().as_slice(), &[JsValue::ZERO]);
}

#[test]
fn resident_batches_use_the_same_slots_as_single_inserts() {
    let mut arena = PagedArena::new();
    for i in 0..PAGE_SIZE as u32 + 3 {
        arena.insert(i);
    }
    // A whole word, a split run, isolated holes and a partial last
    // page exercise the free bitmap and the bump pointer in one batch.
    for i in (0..64).chain(126..130).chain([192, 4031, 4095, 4097]) {
        assert_eq!(arena.remove(i), Some(i));
    }
    let mut single = arena.clone_with(|&item| item);
    let mut ids = [0; 97];
    arena.insert_resident(&mut ids, || 23);
    for id in ids {
        assert_eq!(id, single.insert(23));
    }
    arena.check("reserved", true, |i| single.is_live(i as u32));
    assert!(arena.iter().eq(single.iter()));
    assert_eq!(arena.insert(42), single.insert(42));
}

#[test]
fn shared_literal_arrays_detach_before_writes_and_native_views() {
    let mut rt = JsRuntime::new();
    eval(&mut rt, r#"
        function make(x) { return [1, x, 3, 4]; }
        var warm = make(-0), a = make(-0), b = make(-0), c = make(-0);
        var alt = make(0);
        var target = {}, first = [7, target], p = [7, target], q = [7, target];
    "#);
    let [a, b, c, p, q] = ["a", "b", "c", "p", "q"].map(|name| obj(&mut rt, name));
    let shares = |rt: &JsRuntime, x, y| {
        std::ptr::eq(rt.vm.heap.array(x).unwrap(), rt.vm.heap.array(y).unwrap())
    };
    assert!(a != b && b != c && shares(&rt, a, b) && shares(&rt, b, c));
    assert_eq!(eval(&mut rt, r#"
        function inspect(a,b) {
            let sum=0, x;
            for (let i=0; i<4; i++) sum+=a[i];
            for (let i=0; i<4; i++) {
                x=a[i];
                if (x<0) b[i]=x;
            }
            return sum;
        }
        inspect(a,b)
    "#), JsValue::from_i32(8));
    assert!(shares(&rt, a, b) && shares(&rt, b, c), "a read or skipped store copied shared elements");
    assert!(!shares(&rt, p, q), "equal literals with GC edges must stay private");
    assert_eq!(eval(&mut rt, "Object.is(alt[1], 0) && Object.is(b[1], -0)"), JsValue::TRUE);
    let template = rt.capture_template().unwrap();
    let mut clone = JsRuntime::from_template(&template, rt.budget());
    assert!(shares(&clone, a, b));
    let native = JsValue::from_obj(a);
    assert_eq!(clone.vm.jit_dense_slot(native, true).unwrap().dense, 4);
    assert!(!shares(&clone, a, b) && shares(&rt, a, b));

    // No raw pointer can alias the shared value. A slow read may
    // request stable private storage for a later native read.
    let charged = rt.vm.heap.allocated_bytes;
    assert!(rt.vm.jit_read_dense_slot(native, false).is_none());
    assert!(rt.vm.jit_write_dense_slot(native, false).is_none());
    assert!(rt.vm.jit_dense_slot(native, false).is_some());
    assert!(!shares(&rt, a, b) && shares(&rt, b, c));
    assert!(rt.vm.jit_write_dense_slot(native, true).is_some());
    assert_eq!(rt.vm.heap.allocated_bytes, charged, "private backing was already charged");

    rt.vm.heap.stress_minor_gc(true);
    rt.collect_garbage(None);
    let child = rt.vm.new_object();
    rt.vm.dense_elements_mut(b).unwrap()[2] = JsValue::from_obj(child);
    rt.collect_garbage(None);
    assert!(rt.vm.heap.is_live_obj(child));
    assert_eq!(rt.vm.dense_elements(c).unwrap()[2], JsValue::from_i32(3));
    assert!(!shares(&rt, b, c));
    check_heap(&rt.vm.heap);
    assert_eq!(eval_string(&mut clone, "delete a[0]; b.push(5); [a.join(), b.join(), c.join()].join('|')"),
        ",0,3,4|1,0,3,4,5|1,0,3,4");
    clone.collect_garbage(None);
    check_heap(&clone.vm.heap);
}

#[test]
fn side_sweep_handles_page_holes_and_partially_used_words() {
    let mut arena = PagedArena::new();
    let end = 2 * PAGE_SIZE as u32 + 77;
    for i in 0..end { assert_eq!(arena.insert(i), i); }
    for i in (0..end).step_by(7) { assert_eq!(arena.remove(i), Some(i)); }
    let keep = |i: usize| i < end as usize && i % 7 != 0 && i % 13 == 0 && i >> PAGE_SHIFT != 1;
    let mut marks = vec![0; arena.slot_bound() / 64];
    for i in (0..end as usize).filter(|&i| keep(i)) { marks[i / 64] |= 1u64 << (i % 64); }
    arena.sweep_side(&marks);
    arena.reclaim_empty_pages();
    arena.check("side arena", true, keep);
    assert!(!arena.has_page(1));
    assert_eq!(arena.insert(91), 0);
    assert_eq!(arena.get(0), Some(&91));
}

#[test]
fn paged_arena_reclaims_empty_middle_pages_even_with_high_index_survivor() {
    // The arena alone: one survivor on page 4 keeps only page 4.
    let mut a = PagedArena::<u32>::new();
    for i in 0..20_000u32 {
        assert_eq!(a.insert(i), i, "a fresh arena hands out slots in order");
    }
    assert_eq!(a.page_count(), 5);
    for i in 0..19_999u32 {
        assert_eq!(a.remove(i), Some(i));
    }
    a.check("arena before reclaim", false, |i| i == 19_999);
    assert_eq!(a.reclaim_empty_pages(), 4, "pages 0..4 emptied");
    assert!((0..4).all(|p| !a.has_page(p)) && a.has_page(4), "only the survivor's page stays");
    assert_eq!((a.resident_pages(), a.page_count(), a.live_count()), (1, 5, 1));
    a.check("arena after reclaim", true, |i| i == 19_999);
    // 4,096 more: the survivor's page takes 4,095 (its free slots, then its
    // unused tail) before the lowest hole is made a page again.
    let ids: Vec<u32> = (0..4096).map(|k| a.insert(100_000 + k)).collect();
    assert!(ids[..4095].iter().all(|&i| i >> PAGE_SHIFT == 4), "the resident page fills first");
    assert_eq!(ids[4095], 0, "then the lowest hole");
    assert_eq!(a.resident_pages(), 2);
    for (k, &id) in ids.iter().enumerate() {
        assert_eq!(a.get(id), Some(&(100_000 + k as u32)), "slot {id}");
    }
    assert_eq!(a.get(19_999), Some(&19_999), "the survivor kept its index");
    let live: std::collections::HashSet<usize> = ids.iter().map(|&i| i as usize).chain([19_999]).collect();
    a.check("arena refilled", true, |i| live.contains(&i));

    // A page whose last slot went, not yet reclaimed, restarts at slot 0.
    let mut b = PagedArena::<u32>::new();
    let ids: Vec<u32> = (0..3).map(|k| b.insert(k)).collect();
    for &id in ids.iter().rev() {
        b.remove(id);
    }
    b.check("emptied page", false, |_| false);
    assert_eq!((b.insert(7), b.resident_pages()), (0, 1), "the emptied page restarts at slot 0");
    b.check("emptied page refilled", false, |i| i == 0);

    // 66 full pages (two words of page bits): the open-page and hole scans
    // cross a word, and each picks the lowest candidate.
    let mut c = PagedArena::<u32>::new();
    let n = 66 * PAGE_SIZE as u32;
    (0..n).for_each(|k| assert_eq!(c.insert(k), k));
    let slot = |p: u32, s: u32| (p << PAGE_SHIFT) | s;
    c.remove(slot(65, 9));
    c.remove(slot(3, 5));
    assert_eq!((c.insert(0), c.insert(0), c.insert(0)), (slot(3, 5), slot(65, 9), n), "page 3, then page 65, then a new page");
    for id in (slot(1, 0)..slot(2, 0)).chain(slot(64, 0)..slot(65, 0)) {
        c.remove(id);
    }
    c.check("two pages emptied", false, |i| !(PAGE_SIZE..2 * PAGE_SIZE).contains(&i) && !(64 * PAGE_SIZE..65 * PAGE_SIZE).contains(&i) && i <= n as usize);
    assert_eq!((c.reclaim_empty_pages(), c.resident_pages(), c.resident_slots()), (2, 65, 65 * PAGE_SIZE));
    (0..PAGE_SIZE - 1).for_each(|_| assert!(c.insert(0) >> PAGE_SHIFT == 66, "the open new page fills first"));
    assert_eq!((c.insert(0), c.insert(0)), (slot(1, 0), slot(1, 1)), "then the lowest hole");
    (2..PAGE_SIZE as u32).for_each(|_| assert!(c.insert(0) >> PAGE_SHIFT == 1));
    assert_eq!(c.insert(0), slot(64, 0), "then the hole past the word boundary");
    c.check("holes refilled", true, |i| i < 64 * PAGE_SIZE || i == 64 * PAGE_SIZE || (65 * PAGE_SIZE..67 * PAGE_SIZE).contains(&i));

    // A runtime: 25,000 objects, of which only the last survives.
    let mut rt = JsRuntime::new();
    rt.collect_garbage(None);
    let (base_pages, base_bound) = (rt.vm.heap.objects.resident_pages(), rt.vm.heap.objects.page_count());
    let keep = eval(&mut rt, "var keep = (() => { const all = []; for (let i = 0; i < 25000; i++) all.push({ i }); return all[24999]; })(); keep");
    let page = keep.as_obj().expect("an object").0 as usize >> PAGE_SHIFT;
    assert!(page >= 5 && page > base_bound, "the survivor sits on page {page}, past the {base_bound} realm page(s)");
    rt.collect_garbage(None);
    check_heap(&rt.vm.heap);
    let objects = &rt.vm.heap.objects;
    assert!((base_bound..page).all(|p| !objects.has_page(p)), "every middle page between the realm and the survivor is freed");
    assert!(objects.has_page(page) && objects.page_count() == page + 1);
    assert_eq!(objects.resident_pages(), base_pages + 1, "the realm's pages and the survivor's page");
    eprintln!("paged objects: realm {base_pages} page(s), survivor on page {page}, {} resident after the sweep", objects.resident_pages());
    assert_eq!(eval_string(&mut rt, "String(keep.i)"), "24999");
    // New objects fill the realm's and survivor's pages before any hole.
    eval(&mut rt, "var more = []; for (let i = 0; i < 100; i++) more.push({ i });");
    assert_eq!(rt.vm.heap.objects.resident_pages(), base_pages + 1, "a hundred new objects made no new page");
    check_heap(&rt.vm.heap);
}

#[test]
fn atom_table_sweep_shrinks_entries_maps_and_map_utf16_after_spike() {
    const NAMES: [&str; 4] = ["entries", "map", "free", "map_utf16"];
    const FLOORS: [usize; 4] = [512, 512, 256, 64];
    let mut rt = JsRuntime::new();
    rt.collect_garbage(None);
    let base = rt.vm.atoms.table_sizes();
    // 5,000 string keys and 500 ill-formed UTF-16 keys on objects that die,
    // then one key interned after them on an object that lives on.
    eval(
        &mut rt,
        "var tail = {};
         (() => {
             const o = {}, u = {};
             for (let i = 0; i < 5000; i++) o['transient_key_' + i] = i;
             for (let i = 0; i < 500; i++) u[String.fromCharCode(0xD800) + i] = i;
         })();
         tail['tail_key_' + 1] = 1;",
    );
    let peak = rt.vm.atoms.table_sizes();
    assert!(peak[1].0 >= base[1].0 + 5000 && peak[3].0 >= base[3].0 + 500, "the keys were interned: {base:?} -> {peak:?}");
    rt.collect_garbage(None);
    let held = rt.vm.atoms.table_sizes();
    assert!(held[0].0 > base[0].0 + 5000 && held[2].0 >= 5000, "the tail atom holds the length; the dead keys' slots are free: {held:?}");
    assert!(held[1].0 <= base[1].0 + 16 && held[3].0 <= base[3].0, "the dead keys left both maps: {held:?}");
    eval(&mut rt, "tail = null;");
    rt.collect_garbage(None);
    let end = rt.vm.atoms.table_sizes();
    assert!(end[0].0 < base[0].0 + 64, "entries truncated after the tail atom died: {end:?}");
    for (k, name) in NAMES.iter().enumerate() {
        let ((len, cap), peak_cap) = (end[k], peak[k].1.max(held[k].1));
        let bound = (len * 4).max(FLOORS[k]);
        assert!(cap <= bound, "{name}: capacity {cap} for {len} entries (bound {bound})");
        assert!(peak_cap <= bound || cap < peak_cap, "{name}: the spike's capacity {peak_cap} was given back ({cap})");
    }
    assert!(held[2].1 > (end[2].0 * 4).max(FLOORS[2]) && peak[3].1 > (end[3].0 * 4).max(FLOORS[3]), "the spike grew free and map_utf16 past their bounds");
    eprintln!("atom tables (len, capacity) {NAMES:?}: base {base:?}, peak {peak:?}, held {held:?}, end {end:?}");
}

#[test]
fn vm_embedder_accessors_read_and_write_host_buffer_array_proxy_and_function_kinds() {
    let mut rt = JsRuntime::new();
    let vm = &mut rt.vm;
    let text = vm.new_string("héllo, wörld").as_str_id().unwrap();
    assert_eq!((vm.str_slice(text), &*vm.str_rc(text)), ("héllo, wörld", "héllo, wörld"));

    let proto = Some(vm.realm.object_proto);
    let host = vm.alloc_host_object(proto, HostClassId(7), 42, vec![JsValue::from_i32(1)]);
    rt.set_global("host", JsValue::from_obj(host));
    let vm = &mut rt.vm;
    assert!(vm.is_host_object(host) && !vm.is_host_object(vm.global));
    assert!(vm.set_host_data_id(host, 43) && !vm.set_host_data_id(vm.global, 1));
    vm.host_internal_mut(host).unwrap().push(JsValue::from_i32(2));
    assert_eq!((vm.host_data(host), vm.host_internal(host)), (Some((HostClassId(7), 43)), Some(&[JsValue::from_i32(1), JsValue::from_i32(2)][..])));

    let buffer = vm.new_array_buffer(vec![0; 16]);
    let ta = vm.alloc_typed_array(TypedArrayKind::Uint8, buffer, 4, 8);
    let info = vm.typed_array_info(ta).unwrap();
    assert_eq!((info.kind, info.buffer, info.byte_offset, info.len), (TypedArrayKind::Uint8, buffer, 4, 8));
    assert!(vm.set_typed_array_len(ta, 4) && vm.typed_array_info(ta).unwrap().len == 4 && !vm.set_typed_array_len(buffer, 1));
    let dv = vm.alloc_data_view(buffer, 2, 6);
    assert_eq!(vm.data_view_info(dv).map(|d| (d.buffer, d.byte_offset, d.byte_len)), Some((buffer, 2, 6)));
    assert!(vm.set_data_view_byte_len(dv, 3) && vm.typed_array_info(dv).is_none());
    assert!(vm.is_array_buffer(buffer) && !vm.is_array_buffer(ta));
    assert!([buffer, ta, dv].iter().all(|&o| vm.is_buffer_source(o)) && !vm.is_buffer_source(host));
    for (name, obj) in [("ta", ta), ("dv", dv), ("buf", buffer)] {
        let v = JsValue::from_obj(obj);
        rt.set_global(name, v);
    }
    assert_eq!(eval_string(&mut rt, "ta[0] = 9; dv.setUint8(0, 7); ta.length + ':' + dv.byteLength + ':' + ta.byteOffset"), "4:3:4");
    let vm = &mut rt.vm;
    assert_eq!(vm.array_buffer_bytes(buffer).map(|b| (b[2], b[4])), Some((7, 9)), "the views wrote through to the buffer");
    vm.array_buffer_bytes_mut(buffer).unwrap()[5] = 5;
    assert_eq!(vm.array_buffer_raw(buffer).map(|(b, d)| (b.len(), b[5], d)), Some((16, 5, false)));
    assert!(vm.mark_array_buffer_detached(buffer) && !vm.mark_array_buffer_detached(ta));
    assert_eq!(vm.array_buffer_raw(buffer).map(|(_, d)| d), Some(true));
    assert!(vm.array_buffer_bytes(buffer).is_none() && vm.attached_buffer_vec_mut(buffer).is_none() && vm.array_buffer_vec_mut(buffer).is_some());

    let holes = vm.new_array_with_len(3);
    assert_eq!((vm.array_len(holes), vm.array_elements(holes).map(<[_]>::len)), (Some(3), Some(0)));
    assert!(!vm.array_push_dense(holes, JsValue::from_i32(0)), "a sparse array takes the general path");
    let arr = vm.new_array(Vec::new());
    assert!(vm.array_push_dense(arr, JsValue::from_i32(1)) && vm.array_push_dense(arr, JsValue::from_i32(2)));
    assert_eq!(vm.array_elements(arr), Some(&[JsValue::from_i32(1), JsValue::from_i32(2)][..]));
    assert!(vm.set_array_length_writable(arr, false) && !vm.array_push_dense(arr, JsValue::from_i32(3)));
    assert!(vm.set_array_length_writable(arr, false) && !vm.set_array_length_writable(arr, true), "a read-only length stays read-only");
    rt.set_global("arr", JsValue::from_obj(arr));
    rt.set_global("holes", JsValue::from_obj(holes));
    assert_eq!(eval_string(&mut rt, "arr.join() + ':' + holes.length + ':' + Object.getOwnPropertyDescriptor(arr, 'length').writable"), "1,2:3:false");

    eval(&mut rt, "var F = function F() { this.x = 1; }, A = () => 5, H = { get: (t, k) => k === 'x' ? 'trapped' : t[k] };");
    let [ctor, arrow, handler] = ["F", "A", "H"].map(|g| eval(&mut rt, g).as_obj().unwrap());
    let vm = &mut rt.vm;
    assert!(vm.closure_func(arrow).is_some() && vm.closure_func(host).is_none(), "an arrow is a closure, a host object is not");
    let name = vm.heap.alloc_string("api.js".into());
    let func = crate::parser::parse_script("globalThis.scriptRan = 6 * 7;", &mut vm.atoms)
        .ok()
        .and_then(|(ast, root)| crate::compiler::compile_script(&ast, root, &vm.atoms, &mut vm.heap, name).ok())
        .expect("the script compiles");
    let bound = vm.alloc_bound_fn(Some(vm.realm.function_proto), ctor, JsValue::UNDEFINED, vec![JsValue::from_i32(4)]);
    assert_eq!(vm.bound_fn_parts(bound), Some((ctor, JsValue::UNDEFINED)));
    let proxy = vm.alloc_proxy(Some(ctor), Some(handler), true, true);
    assert!(vm.has_proxies);
    let p = vm.proxy_info(proxy).unwrap();
    assert_eq!((p.target, p.handler, p.callable, p.constructable), (Some(ctor), Some(handler), true, true));
    let checks = [ctor, arrow, bound, proxy, host].map(|o| vm.is_constructor(JsValue::from_obj(o)));
    assert_eq!(checks, [true, false, true, true, false], "IsConstructor of F, an arrow, bound F, a proxy of F, a host object");
    assert!(!vm.is_constructor(JsValue::from_i32(1)));
    let script = vm.alloc_script_closure(func);
    assert_eq!(vm.closure_func(script), Some(func));
    for (name, obj) in [("bound", bound), ("proxied", proxy), ("script", script)] {
        rt.set_global(name, JsValue::from_obj(obj));
    }
    assert_eq!(eval_string(&mut rt, "script(); new bound().x + ':' + proxied.x + ':' + scriptRan"), "1:trapped:42");
    rt.collect_garbage(None);
    check_heap(&rt.vm.heap);
    let vm = &rt.vm;
    assert_eq!((vm.host_data(host), vm.host_internal(host).map(<[_]>::len)), (Some((HostClassId(7), 43)), Some(2)), "the host wrapper lived on");
}

#[test]
fn vm_embedder_views_buffers_and_appends_keep_engine_invariants() {
    let mut rt = JsRuntime::new();
    // Fixed views an embedder makes on a resizable buffer follow `resize`
    // as script-made ones do: out of bounds while it is too short, then
    // back at the length they were last given.
    let rab = obj(&mut rt, "var rab = new ArrayBuffer(16, { maxByteLength: 32 }); var track = new Uint8Array(rab); rab");
    let track = obj(&mut rt, "track");
    let vm = &mut rt.vm;
    let ta = vm.alloc_typed_array(TypedArrayKind::Uint16, rab, 4, 4);
    let dv = vm.alloc_data_view(rab, 8, 8);
    assert!(!vm.set_typed_array_len(track, 2), "a length-tracking view follows its buffer");
    assert!(!vm.set_typed_array_len(ta, 7) && !vm.set_data_view_byte_len(dv, 9), "a range past the buffer is refused");
    assert!(vm.set_typed_array_len(ta, 3) && vm.typed_array_info(ta).unwrap().len == 3);
    rt.set_global("ta", JsValue::from_obj(ta));
    rt.set_global("dv", JsValue::from_obj(dv));
    let shrunk = "rab.resize(8); [ta.length, track.length, (() => { try { return dv.getUint8(0); } catch (e) { return e.name; } })()].join()";
    assert_eq!(eval_string(&mut rt, shrunk), "0,8,TypeError", "out of bounds, not a stale range");
    assert_eq!(eval_string(&mut rt, "rab.resize(16); dv.setUint8(7, 9); [ta.length, dv.byteLength, track.length, new Uint8Array(rab)[15]].join()"), "3,8,16,9");

    // A shared buffer's bytes live in its block, never in its placeholder;
    // immutable, shared and keyed buffers refuse writes and detaching.
    let sab = obj(&mut rt, "var sab = new SharedArrayBuffer(8); new Uint8Array(sab)[0] = 5; sab");
    let imm = obj(&mut rt, "new ArrayBuffer(4).transferToImmutable()");
    let vm = &mut rt.vm;
    let keyed = vm.new_array_buffer_with_detach_key(vec![1; 8], 77);
    assert!(!vm.is_array_buffer(sab) && vm.is_buffer_source(sab) && vm.shared_block(sab).is_some_and(|b| b.byte_len() == 8));
    assert!(vm.array_buffer_raw(sab).is_none() && vm.array_buffer_bytes(sab).is_none(), "no read of a shared buffer's placeholder");
    for (name, b) in [("shared", sab), ("immutable", imm)] {
        assert!(vm.array_buffer_bytes_mut(b).is_none() && vm.array_buffer_vec_mut(b).is_none() && vm.attached_buffer_vec_mut(b).is_none(), "{name}: no write");
    }
    assert_eq!(vm.array_buffer_bytes(imm), Some(&[0u8; 4][..]), "an immutable buffer still reads");
    assert!(vm.array_buffer_bytes_mut(rab).is_some() && vm.attached_buffer_vec_mut(rab).is_none(), "a resizable buffer's bytes, not its vector");
    for (name, b) in [("shared", sab), ("immutable", imm), ("keyed", keyed)] {
        assert!(!vm.mark_array_buffer_detached(b), "{name} cannot be detached");
    }
    assert_eq!(vm.array_buffer_raw(keyed), Some((&[1u8; 8][..], false)), "the keyed buffer is untouched");
    assert!(vm.mark_array_buffer_detached(rab) && vm.heap.resizable.get(&rab.0).is_some_and(|r| r.views.is_empty()), "views forgotten");
    assert_eq!(eval_string(&mut rt, "[rab.detached, track.length, ta.length, new Uint8Array(sab)[0]].join()"), "true,0,0,5");

    // `array_push_dense` declines what a script store would not just append.
    let proto_arr = obj(&mut rt, "var protoArr = []; var child = Object.create(protoArr); protoArr");
    let vm = &mut rt.vm;
    let dict = vm.new_array(Vec::new());
    vm.to_dictionary(dict);
    assert!(!vm.array_push_dense(dict, JsValue::from_i32(1)), "a dictionary array keeps its elements as properties");
    assert!(!vm.array_push_dense(proto_arr, JsValue::from_i32(1)), "a prototype's new element would bypass its caches");
    let epoch = vm.proto_epoch;
    assert!(vm.set_array_length_writable(proto_arr, false) && vm.proto_epoch != epoch, "a prototype's length change invalidates");
    rt.set_global("dict", JsValue::from_obj(dict));
    assert_eq!(eval_string(&mut rt, "[dict.length, protoArr.length, child[0], Object.getOwnPropertyDescriptor(protoArr, 'length').writable].join()"), "0,0,,false");
    let mut guarded = JsRuntime::new();
    let arr = obj(&mut guarded, "var hits = 0; Object.defineProperty(Array.prototype, 0, { set(v) { hits++; }, configurable: true }); var a = []; a");
    assert!(!guarded.vm.array_push_dense(arr, JsValue::from_i32(1)), "an inherited setter at the index runs instead");
    assert_eq!(eval_string(&mut guarded, "a[0] = 1; hits + ':' + a.length"), "1:0");
    rt.collect_garbage(None);
    check_heap(&rt.vm.heap);
}

#[test]
fn template_capture_counts_ropes_as_flat_strings_and_refuses_past_the_budget() {
    let mut rt = JsRuntime::with_budget(JsBudget { max_heap_bytes: 8 << 20, ..JsBudget::default() });
    // A chain of 1,000 prefixes would flatten to 16 MB of text.
    let s = eval(&mut rt, "var s = ''; for (let i = 0; i < 1000; i++) s += 'abcdefghijklmnopqrstuvwxyz012345'; s").as_str_id().unwrap();
    eval(&mut rt, "var a = 'x'.repeat(64), b = 'y'.repeat(64); var cached = a + b; var uncached = cached + a;");
    let [cached, uncached] = ["cached", "uncached"].map(|g| eval(&mut rt, g).as_str_id().unwrap());
    assert!(rt.capture_template().is_none(), "the chain's flat text is past the budget");
    assert!(rt.vm.heap.ropes.iter().all(|(_, n)| n.flat.get().is_none()), "refused before flattening any rope");
    assert_eq!(rt.vm.heap.str(s).len(), 32_000);
    rt.collect_garbage(None);
    let heap = &rt.vm.heap;
    assert!(matches!(heap.str_entry(s), JsString::Flat { .. }) && heap.ropes.live_count() == 2, "only cached and uncached are ropes");
    assert_eq!(heap.str(cached).len(), 128, "cached is read once, uncached never");
    // The template holds both as flat strings: its count is what a sweep
    // of the clone finds (128 + 192 bytes of text for two rope nodes).
    let template = rt.capture_template().expect("an idle runtime is capturable");
    let mut clone = JsRuntime::from_template(&template, rt.budget());
    assert!(matches!(clone.vm.heap.str_entry(uncached), JsString::Flat { .. }) && clone.vm.heap.ropes.live_count() == 0);
    let before = (clone.vm.heap.allocated_bytes, clone.vm.heap.allocated_since_gc());
    clone.collect_garbage(None);
    check_heap(&clone.vm.heap);
    assert_eq!(clone.vm.heap.allocated_bytes, before.0, "the clone's count matches its sweep");
    assert_eq!((before.1, rt.vm.heap.allocated_since_gc()), (0, 0), "the clone's pending garbage is the source's: none");
    assert_eq!(eval_string(&mut clone, "uncached.length + ':' + uncached.slice(-3)"), "192:xxx");
}

#[test]
fn js_object_is_64_bytes_and_js_string_is_24_bytes() {
    use crate::object::{ArrayData, ClosureData, JsObject, ObjectKind};
    let sizes = [
        ("ObjectKind", size_of::<ObjectKind>()),
        ("JsObject", size_of::<JsObject>()),
        ("Option<JsObject>", size_of::<Option<JsObject>>()),
        ("JsString", size_of::<JsString>()),
        ("Option<JsString>", size_of::<Option<JsString>>()),
        ("ArrayData", size_of::<ArrayData>()),
        ("Option<ArrayData>", size_of::<Option<ArrayData>>()),
        ("ClosureData", size_of::<ClosureData>()),
        ("Option<ClosureData>", size_of::<Option<ClosureData>>()),
    ];
    eprintln!("sizes: {sizes:?}");
    let got = sizes.map(|(_, n)| n);
    if cfg!(target_pointer_width = "64") {
        assert_eq!(got, [16, 64, 64, 24, 24, 32, 32, 24, 24], "slot sizes: {sizes:?}");
        assert_eq!((crate::gc::OBJECT_BYTES, STRING_BYTES), (64, 24), "the heap counts what a slot takes");
    } else {
        assert!(got[0] <= 16 && got[2] <= 64 && got[4] <= 16, "32-bit slot sizes: {sizes:?}");
    }
    // Every kind whose payload moved out of the object still behaves:
    // arrays, capturing closures and `super`, views over a buffer, a bound
    // function, a revocable proxy, Map and array iterators, `arguments`.
    let mut rt = JsRuntime::new();
    let out = eval_string(
        &mut rt,
        "function counter() { let n = 0; return () => ++n; }
         const c = counter(); c(); c();
         const a = [1, 2, 3]; a.push(4); a[10] = 5;
         const buf = new ArrayBuffer(8), u = new Uint16Array(buf, 2, 2), dv = new DataView(buf); u[1] = 513;
         const b = Math.max.bind(null, 7);
         const { proxy, revoke } = Proxy.revocable({ x: 1 }, {}); const px = proxy.x; revoke();
         let revoked; try { proxy.x; } catch (e) { revoked = e instanceof TypeError; }
         const first = new Map([[1, 'a']]).entries().next().value[1];
         const args = (function () { return arguments.length; })(1, 2, 3);
         class B { m() { return 'b'; } } class D extends B { m() { return super.m() + 'd'; } }
         [c(), a.length, dv.getUint8(4), dv.getUint8(5), u.byteOffset, b(3), px, revoked, first, args, new D().m(),
          [...[5, 6].entries()].join('|')].join()",
    );
    assert_eq!(out, "3,11,1,2,2,7,1,true,a,3,bd,0,5|1,6");
    rt.collect_garbage(None);
    check_heap(&rt.vm.heap);
}

#[test]
fn js_string_inline_small_strings_avoid_rc_heap_alloc_and_match_utf16_semantics() {
    use crate::js_string::INLINE_STR_MAX as MAX;
    let mut rt = JsRuntime::new();
    let vm = &mut rt.vm;
    // (text, UTF-16 length): up to MAX bytes the text lives in the slot and
    // the heap counts the slot alone; one byte more is a shared `Rc<str>`.
    let cases = [
        (String::new(), 0),
        ("abc".to_string(), 3),
        ("héllo".to_string(), 5),
        ("😀".to_string(), 2),
        ("x".repeat(MAX), MAX),
        (format!("{}é", "x".repeat(MAX - 2)), MAX - 1),
        ("x".repeat(MAX + 1), MAX + 1),
        (format!("{}😀", "x".repeat(MAX - 3)), MAX - 1),
    ];
    for (text, utf16_len) in &cases {
        let before = vm.heap.allocated_bytes;
        let id = vm.heap.alloc_str(text);
        let inline = text.len() <= MAX;
        let e = vm.heap.str_entry(id);
        let what = format!("{text:?}");
        assert_eq!(matches!(e, JsString::Inline { .. }), inline, "{what}: inline iff it fits");
        assert_eq!((e.byte_len(), e.utf16_len(), e.is_ascii()), (text.len(), *utf16_len, text.is_ascii()), "{what}: lengths");
        let charged = vm.heap.allocated_bytes - before;
        assert_eq!(charged, STRING_BYTES + if inline { 0 } else { text.len() }, "{what}: bytes counted");
        assert_eq!((vm.heap.str(id), &*vm.heap.str_rc(id), &*vm.heap.str_buf(id)), (&**text, &**text, &**text), "{what}: text");
    }
    // Every other way a short string is made stores it inline too: the
    // rooted caches, integer keys, UTF-16 (lossy text of a lone surrogate
    // kept beside its exact units) and short concatenations.
    let cached = [vm.empty_str, vm.ascii_chars[b'A' as usize], vm.small_int_strs[255], vm.int_to_str_id(-1_234_567_890)];
    assert!(cached.iter().all(|&s| matches!(vm.heap.str_entry(s), JsString::Inline { .. })), "caches and int keys");
    assert_eq!(vm.heap.str(cached[3]), "-1234567890");
    let wide = vm.heap.alloc_utf16(&[0x4e2d, 0x6587]);
    let lone = vm.heap.alloc_utf16(&[0xD800, b'x' as u16]);
    assert!([wide, lone].iter().all(|&s| matches!(vm.heap.str_entry(s), JsString::Inline { .. })), "UTF-16 strings");
    assert_eq!((vm.heap.str(wide), vm.heap.str_entry(wide).utf16_len(), vm.heap.str_entry(lone).utf16_len()), ("中文", 2, 2));
    assert!(vm.heap.is_ill_formed(lone) && !vm.heap.is_ill_formed(wide), "a lone surrogate keeps its exact units");
    let out = eval_string(
        &mut rt,
        "var s = 'héllo😀', p = 'ab', short = p + 'cd', mid = p + 'x'.repeat(20), long = mid + 'y'.repeat(10);
         [s.length, s.charCodeAt(1), s.codePointAt(5), s.slice(5), s.indexOf('l'), (s + '!').length, s.split('').length,
          short, mid.length, String(12345), (-7).toString(), String.fromCharCode(0x4e2d, 0x6587), '\\uD800'.length,
          ('\\uD800' + 'x').charCodeAt(0), s.at(-1) === '\\uDE00'].join()",
    );
    assert_eq!(out, "7,233,128512,😀,2,8,7,abcd,22,12345,-7,中文,1,55296,true");
    let kinds = ["short", "mid", "long"].map(|g| match str_slot(&mut rt, g) {
        JsString::Inline { .. } => "inline",
        JsString::Flat { .. } => "flat",
        JsString::Rope { .. } => "rope",
    });
    assert_eq!(kinds, ["inline", "flat", "rope"], "a concatenation is inline up to MAX bytes, flat below 32, a rope from 32");
    rt.collect_garbage(None);
    check_heap(&rt.vm.heap);
    assert_eq!(eval_string(&mut rt, "short + s.length"), "abcd7", "inline strings survive the sweep");
}

#[test]
fn dormant_arrows_keep_final_locals_and_shared_ancestors_across_gc() {
    let mut rt = JsRuntime::new();
    eval(&mut rt, r#"
        function outer(shared) {
            return function factory(a, b, c, d, obj) {
                return () => {
                    obj.reads++;
                    return [++shared, ++a, b, c, d, obj.reads, obj.self === obj].join();
                };
            };
        }
        var factory = outer(10), first = factory(1,2,3,4,{reads:0});
        var obj = {reads:10}; obj.self = obj;
        var second = factory(5,6,7,8,obj); obj = null;
    "#);
    let closures = [obj(&mut rt, "first"), obj(&mut rt, "second")];
    for id in closures {
        assert!(matches!(rt.vm.heap.closure_data(id), Some(crate::object::ClosureData::Deferred { locals: 5, .. })));
    }
    rt.collect_garbage(None);
    let template = rt.capture_template().unwrap();
    rt.vm.heap.stress_minor_gc(true);
    assert_eq!(eval_string(&mut rt, "first()"), "11,2,2,3,4,1,false");
    assert!(!rt.vm.jit_closure_ready(closures[1]));
    assert_eq!(eval_string(&mut rt, "second()"), "12,6,6,7,8,11,true");
    assert!(closures.iter().all(|&id| rt.vm.jit_closure_ready(id)));
    rt.collect_garbage(None);
    assert_eq!(eval_string(&mut rt, "first()"), "13,3,2,3,4,2,false");
    assert!(rt.vm.heap.minor_gc_runs() > 0);
    let mut clone = JsRuntime::from_template(&template, rt.budget());
    assert_eq!(eval_string(&mut clone, "second()"), "11,6,6,7,8,11,true");
    eval(&mut rt, "first = null; second = null; factory = null");
    rt.vm.heap.stress_minor_gc(false);
    rt.collect_garbage(None);
    check_heap(&rt.vm.heap);
}

#[test]
fn private_cells_close_at_creation_but_live_parent_reads_keep_the_stack_alias() {
    let mut rt = JsRuntime::new();
    let check = rt.register_native_fn("closed", 1, |cx, _, args| {
        let id = args[0].as_obj().unwrap();
        let cell = cx.vm.heap.capture_cells(id)[0];
        let closed = matches!(cx.vm.heap.upvalue(cell), crate::gc::Upvalue::Closed(_));
        cx.collect_garbage();
        Ok(JsValue::from_bool(closed))
    });
    rt.set_global("closed", JsValue::from_obj(check));
    assert_eq!(eval_string(&mut rt, r#"
        function sole(a) {
            let f = () => ++a;
            return [closed(f), f(), f()];
        }
        function alias(a) {
            let f = () => ++a;
            return [closed(f), f(), a];
        }
        sole(10).concat(alias(20)).join()
    "#), "true,11,12,false,21,21");
}

#[test]
fn escaping_captures_keep_aliases_through_eval_with_and_sibling_writes() {
    let mut rt = JsRuntime::new();
    rt.vm.heap.stress_minor_gc(true);
    assert_eq!(eval_string(&mut rt, r#"
        function siblings(a,b,c,d,e) {
            let read = () => a + b + c + d + e;
            let write = v => { a = v; };
            b = 10;
            return [read, write];
        }
        function dynamic(a,b,c,d,e) {
            let reader;
            with ({b:20}) reader = () => a + b + c + d + e;
            eval('a = 8');
            return reader;
        }
        function mapped(a,b,c,d,e) {
            let read = () => a + b + c + d + e;
            arguments[0] = 9;
            return read;
        }
        function loop(a,b,c,d,e) {
            let reads = [];
            for (let i=0; i<2; ++i) {
                reads.push(() => a + b + c + d + e + i);
                ++a;
            }
            (0,eval)('var a = 99');
            return reads.map(f => f());
        }
        let pair = siblings(1,2,3,4,5);
        pair[1](7);
        [pair[0](), dynamic(1,2,3,4,5)(), mapped(1,2,3,4,5)(), loop(1,2,3,4,5)].join()
    "#), "29,40,23,17,18");
}

#[test]
fn inline_and_boxed_captures_share_cells_across_gc_and_snapshot() {
    use crate::object_data::CLOSURE_DATA_BYTES;
    use crate::value::UpvalueId;
    let mut rt = JsRuntime::new();
    eval(&mut rt, r#"
        var saved = (function(a, b, c, d, e) {
            return [x => a = x, () => a.n + b + c + d, () => a.n + b + c + d + e, () => a.n + b];
        })({n:1}, 2, 3, 4, 5);
        var method = ({__proto__: {x: 17}, read() { return () => super.x; }}).read;
        var home = method();
    "#);
    for (i, len) in [(0, 1), (1, 4), (2, 5), (3, 2)] {
        let id = obj(&mut rt, &format!("saved[{i}]"));
        assert_eq!(rt.vm.heap.capture_cells(id).len(), len);
        if len <= 2 {
            assert!(rt.vm.heap.closure_data(id).is_none(), "cells must fit in the object");
            continue;
        }
        let data = rt.vm.heap.closure_data(id).unwrap();
        let spill = if len > 4 { len * size_of::<UpvalueId>() } else { 0 };
        assert_eq!(data.bytes(), CLOSURE_DATA_BYTES + spill);
    }
    let method = obj(&mut rt, "method");
    let arrow = obj(&mut rt, "home");
    assert!(rt.vm.heap.closure_data(method).is_none());
    let owner = rt.vm.heap.closure_home(method).unwrap();
    assert_eq!(rt.vm.heap.closure_home(arrow), Some(owner));
    eval(&mut rt, "method = null");
    rt.collect_garbage(None);
    let template = rt.capture_template().unwrap();
    let mut clone = JsRuntime::from_template(&template, rt.budget());
    clone.vm.heap.stress_minor_gc(true);
    clone.collect_garbage(None);
    eval(&mut clone, "saved[0]({n:30}); 0");
    clone.collect_garbage(None);
    assert!(clone.vm.heap.minor_gc_runs() > 0);
    let read = "[saved[1](), saved[2](), home(), saved[3]()].join()";
    assert_eq!(eval_string(&mut clone, read), "39,44,17,32");
    assert_eq!(eval_string(&mut rt, read), "10,15,17,3");
}

#[test]
fn side_arenas_reclaim_array_and_closure_pages_and_inline_host_promotes_lazily() {
    use crate::gc::{GcTracer, HostTraceHook, OBJECT_BYTES};
    use crate::object::ObjectKind;
    let mut rt = JsRuntime::new();
    rt.collect_garbage(None);
    let heap = &rt.vm.heap;
    let base = (heap.arrays.resident_pages(), heap.closures.resident_pages(), heap.arrays.live_count(), heap.closures.live_count());
    // Three pages each of arrays and capturing closures, the last pair kept.
    let n = 3 * PAGE_SIZE;
    eval(&mut rt, &format!("var junk = []; for (let i = 0; i < {n}; i++) {{ let k = i, l = 1, m = -1; junk.push([k], () => k + l + m); }} var keep = junk.slice(-2); 0"));
    let heap = &rt.vm.heap;
    let peak = (heap.arrays.resident_pages(), heap.closures.resident_pages());
    assert!(peak.0 >= base.0 + 3 && peak.1 >= base.1 + 3, "the spike filled pages: {base:?} -> {peak:?}");
    let closures = heap.closures.live_count();
    eval(&mut rt, "var plain = []; for (let i = 0; i < 100; i++) plain.push(function () { return 1; }); 0");
    assert_eq!(rt.vm.heap.closures.live_count(), closures, "a closure that captured nothing has no side entry");
    eval(&mut rt, "junk = null; plain = null; 0");
    rt.collect_garbage(None);
    check_heap(&rt.vm.heap);
    let heap = &rt.vm.heap;
    let now = (heap.arrays.resident_pages(), heap.closures.resident_pages(), heap.arrays.live_count(), heap.closures.live_count());
    // The survivors sit at the top, so their page (and one it may spill
    // into) stays; every page the spike emptied is gone.
    assert!(now.0 <= base.0 + 2 && now.1 <= base.1 + 2 && peak.0 >= now.0 + 2 && peak.1 >= now.1 + 2, "the sweep freed the emptied pages: {base:?} -> {peak:?} -> {now:?}");
    assert!(now.2 <= base.2 + 2 && now.3 <= base.3 + 1, "only `keep`, its array and its closure stay: {base:?} -> {now:?}");
    assert_eq!(eval_string(&mut rt, "keep[0][0] + ':' + keep[1]()"), format!("{}:{}", n - 1, n - 1));

    // A host wrapper is inline until it gets a slot.
    let vm = &mut rt.vm;
    let proto = Some(vm.realm.object_proto);
    let before = vm.heap.allocated_bytes;
    let bare = vm.alloc_host_object(proto, HostClassId(3), 10, Vec::new());
    assert_eq!(vm.heap.allocated_bytes - before, OBJECT_BYTES, "a wrapper without slots costs its object only");
    assert_eq!((vm.host_data(bare), vm.host_internal(bare)), (Some((HostClassId(3), 10)), Some(&[][..])));
    assert!(vm.set_host_data_id(bare, 11) && matches!(vm.heap.obj(bare).kind, ObjectKind::Host { data_id: 11, .. }), "repointed in place");
    vm.host_internal_mut(bare).unwrap().push(JsValue::from_i32(5));
    assert!(matches!(vm.heap.obj(bare).kind, ObjectKind::HostWithSlots(_)), "its first slot boxes the slots");
    assert_eq!((vm.host_data(bare), vm.host_internal(bare)), (Some((HostClassId(3), 11)), Some(&[JsValue::from_i32(5)][..])));
    let slotted = vm.alloc_host_object(proto, HostClassId(3), 12, vec![JsValue::from_i32(6)]);
    let inline = vm.alloc_host_object(proto, HostClassId(3), 13, Vec::new());
    assert!(matches!(vm.heap.obj(slotted).kind, ObjectKind::HostWithSlots(_)) && matches!(vm.heap.obj(inline).kind, ObjectKind::Host { .. }));
    let held = vm.new_object();
    vm.host_internal_mut(slotted).unwrap().push(JsValue::from_obj(held));
    let hosts = vm.new_array([bare, slotted, inline].map(JsValue::from_obj).to_vec());
    rt.set_global("hosts", JsValue::from_obj(hosts));

    #[derive(Default)]
    struct Hook {
        traced: Vec<u64>,
        finalized: Vec<u64>,
    }
    impl HostTraceHook for Hook {
        fn mark_host_roots(&mut self, _: &mut GcTracer<'_>) {}
        fn trace_host_object(&mut self, _: HostClassId, data_id: u64, _: &mut GcTracer<'_>) {
            self.traced.push(data_id);
        }
        fn finalize_host_object(&mut self, _: HostClassId, data_id: u64) {
            self.finalized.push(data_id);
        }
    }
    let mut hook = Hook::default();
    rt.collect_garbage(Some(&mut hook));
    hook.traced.sort();
    assert_eq!((hook.traced.as_slice(), hook.finalized.as_slice()), (&[11, 12, 13][..], &[][..]), "both kinds are traced");
    assert!(rt.vm.heap.objects.is_live(held.0), "a value held only in a host slot is traced");
    eval(&mut rt, "hosts = null; 0");
    let mut hook = Hook::default();
    rt.collect_garbage(Some(&mut hook));
    hook.finalized.sort();
    assert_eq!(hook.finalized, [11, 12, 13], "both kinds are finalized");
    assert!(!rt.vm.heap.objects.is_live(held.0), "the slot's value died with its wrapper");
    check_heap(&rt.vm.heap);

    // Overwriting an array or a capturing closure with `set_object_kind`
    // frees its side-arena entry immediately without waiting for a sweep.
    let dead_arr = obj(&mut rt, "[10, 20]");
    let dead_closure = obj(&mut rt, "(() => { let x = 2, y = 3, z = 4; return () => x + y + z; })()");
    let before_overwrite = (rt.vm.heap.arrays.live_count(), rt.vm.heap.closures.live_count());
    rt.vm.set_object_kind(dead_arr, ObjectKind::Ordinary);
    rt.vm.set_object_kind(dead_closure, ObjectKind::Ordinary);
    assert_eq!(
        (rt.vm.heap.arrays.live_count(), rt.vm.heap.closures.live_count()),
        (before_overwrite.0 - 1, before_overwrite.1 - 1),
        "set_object_kind frees overwritten array and closure side entries immediately"
    );
    check_heap(&rt.vm.heap);
}
