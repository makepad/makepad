    use super::*;
    use std::sync::Arc;

    fn test_draw_call(uniforms_gen: u64) -> CxDrawCall {
        CxDrawCall {
            draw_shader_id: DrawShaderId { index: 0 },
            options: CxDrawShaderOptions::default(),
            append_group_id: 0,
            total_instance_slots: 0,
            draw_call_uniforms: DrawCallUniforms::default(),
            geometry_id: None,
            dyn_uniforms: vec![0.0; 4],
            #[cfg(not(target_arch = "wasm32"))]
            storage_buffers: Vec::new(),
            texture_slots: Default::default(),
            uniform_buffer_slots: Default::default(),
            instance_dirty: true,
            uniforms_dirty: true,
            uniforms_gen,
            turtle_depth: 0.0,
            pick_id: 0,
        }
    }

    #[test]
    fn inactive_retained_slots_preserve_real_upload_receipts() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let list = DrawList::new(&mut cx);
        let publication = crate::retained_instances::RetainedInstances::new(3, Arc::from([1.0,2.0,3.0])).unwrap();
        let items = &mut cx.draw_lists[list.id()].draw_items;
        items.push_item(1, CxDrawKind::DrawCall(test_draw_call(1)));
        let item = &mut items[0];
        item.retained_instances = Some(publication.clone());
        item.retained_instance_id = publication.id();
        item.retained_instance_count = 1;
        item.retained_schema = 7;
        item.resident_schema = 7;
        item.consumed_instance_id = publication.id();
        item.consumed_schema = 7;
        item.consumed_serial = 12;
        item.instance_upload_pending = false;
        item.kind.draw_call_mut().unwrap().instance_dirty = false;
        assert!(items.suspend_retained(0));
        assert!(!items[0].retained_gpu_evicted);
        assert_eq!(items[0].retained_instance_id, publication.id());
        assert_eq!(items[0].consumed_serial,12);
        assert!(!items[0].retained_upload_needed());
        items[0].retained_instance_count = 1;
        assert!(!items[0].retained_upload_needed(), "returning to a resident stage needs no copy");
        assert!(items[0].retained_consumption_complete(12));
        items[0].retained_gpu_evicted = true;
        items[0].instance_upload_pending = true;
        items.suspend_retained(0);
        assert!(!items[0].retained_upload_needed(), "cold hidden content pauses admission");
        items[0].retained_instance_count = 1;
        assert!(items[0].retained_upload_needed(), "pressure-evicted visible content must retry");
        assert!(!items[0].retained_consumption_complete(12), "never forge a resident receipt");
    }

    #[test]
    fn uploaded_retained_scratch_retires_without_losing_residency() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.draw_lists.1.recordings.configure(1 << 20);
        let list = DrawList::new(&mut cx);
        let publication = crate::retained_instances::RetainedInstances::new(3, Arc::from([1.0, 2.0, 3.0])).unwrap();
        let mut call = test_draw_call(1);
        call.total_instance_slots = 3;
        let item = cx.draw_lists[list.id()].draw_items.push_item(1, CxDrawKind::DrawCall(call));
        item.instances.as_mut().unwrap().reserve(16 << 10);
        item.retained_instances = Some(publication.clone());
        item.retained_instance_count = 1;
        // A partial copy does not release its staging storage.
        item.instance_upload_pending = true;
        let bytes = cx.draw_lists.1.recordings.bytes();
        let pool = cx.task_pool();
        cx.draw_lists.1.copied(12, 12, std::time::Duration::ZERO);
        for frame in 0..20 {
            cx.draw_lists.retire_free_items(&pool, frame, |_| ());
            cx.draw_lists.join_retirement_workers::<()>();
        }
        assert_eq!(cx.draw_lists.1.recordings.bytes(), bytes);
        let item = &mut cx.draw_lists[list.id()].draw_items[0];
        item.instance_upload_pending = false;
        item.kind.draw_call_mut().unwrap().instance_dirty = false;
        item.retained_instance_id = publication.id();
        cx.draw_lists[list.id()].draw_items.record_consumption(0, 12);
        cx.draw_lists.1.copied(12, 12, std::time::Duration::ZERO);
        // Each frame that leaves work pending gave it to workers: join them, then the next frame.
        // (Bounded frames of sleep lost to a loaded box: the disposal job had not run yet.)
        let mut frame = 20;
        while cx.draw_lists.retire_free_items(&pool, frame, |_| ()) {
            cx.draw_lists.join_retirement_workers::<()>();
            frame += 1;
        }
        assert!(!cx.draw_lists.has_pending_instance_retirements());
        assert_eq!(cx.draw_lists.1.recordings.bytes(), 0, "storage actually freed, not just uncharged");
        let item = &cx.draw_lists[list.id()].draw_items[0];
        assert_eq!(item.instances.as_ref().unwrap().capacity(), 0);
        assert!(item.retained_consumption_complete(12));
        assert_eq!(item.retained_instances.as_ref().unwrap().data(), publication.data());
        cx.draw_lists.evict_retained_item(list.id(), 0);
        assert!(cx.draw_lists[list.id()].draw_items[0].retained_upload_needed());
        assert_eq!(cx.draw_lists[list.id()].draw_items[0].retained_instances.as_ref().unwrap().data(), publication.data());
    }

    #[test]
    fn retained_binding_waits_for_matching_bytes_and_backend_consumption() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let list = DrawList::new(&mut cx);
        let mut call = test_draw_call(1);
        call.total_instance_slots = 3;
        let resource =
            crate::retained_instances::RetainedInstances::new(3, Arc::from([1.0, 2.0, 3.0]))
                .unwrap();
        let item = cx.draw_lists[list.id()]
            .draw_items
            .push_item(1, CxDrawKind::DrawCall(call));
        item.retained_instances = Some(resource.clone());
        item.retained_schema = 7;
        item.retained_instance_count = 1;
        assert!(item.blocks_present(0), "ordinary surface must wait for its first backing");
        item.retained_progressive = true;
        assert!(!item.blocks_present(0), "optional detail must not hold the window");
        assert!(!item.retained_binding_ready());
        item.retained_instance_id = resource.id();
        item.resident_schema = 7;
        assert!(item.retained_binding_ready());
        assert_ne!(
            item.consumed_instance_id,
            resource.id(),
            "upload is not presentation"
        );
        item.consumed_instance_id = resource.id();
        item.consumed_schema = 7;
        item.consumed_serial = 12;
        assert!(
            !item.retained_consumption_complete(11),
            "a delayed fence keeps presentation outstanding"
        );
        assert!(item.retained_consumption_complete(12));
        item.retained_schema = 8;
        item.resident_schema = 8;
        assert!(
            !item.retained_consumption_complete(12),
            "the same bytes with new bindings require a new consumption receipt"
        );
        let next = crate::retained_instances::RetainedInstances::new(3, Arc::from([4.0, 5.0, 6.0]))
            .unwrap();
        item.retained_instances = Some(next);
        item.retained_schema = 8;
        item.instance_upload_pending = true;
        assert!(item.retained_presentable(1), "progressive replacement keeps same-schema resident ink");
        assert!(!item.retained_presentable(0), "no fabricated backing");
        item.retained_schema = 9;
        assert!(!item.retained_presentable(1), "layout/stage change cannot reuse stale structure bindings");
        item.retained_schema = 8;
        item.retained_gpu_evicted = true;
        assert!(!item.retained_presentable(1), "an evicted allocation is not resident ink");
        item.retained_gpu_evicted = false;
        assert!(!item.draw_consumption_complete(100), "kept ink does not acknowledge the new publication");
        item.instance_upload_pending = false;
        assert!(
            !item.retained_binding_ready(),
            "old bytes cannot use new layout/font metadata"
        );
        assert!(
            !item.retained_consumption_complete(100),
            "a later fence cannot validate a different generation"
        );
        cx.draw_lists[list.id()].draw_items.clear();
        assert!(
            cx.draw_lists[list.id()]
                .draw_items
                .item_at_redraw(0, 1)
                .is_some(),
            "beginning the next list does not erase a backend receipt"
        );
        cx.draw_lists[list.id()]
            .draw_items
            .push_item(2, CxDrawKind::DrawCall(test_draw_call(2)));
        assert!(
            cx.draw_lists[list.id()]
                .draw_items
                .item_at_redraw(0, 1)
                .is_none(),
            "a reused slot is a different recording"
        );
        let item = &mut cx.draw_lists[list.id()].draw_items[0];
        assert!(!item.retained_progressive, "slot reuse must reset the optional-detail policy");
        assert!(
            !item.draw_consumption_complete(100),
            "ordinary replacement cannot inherit the previous receipt"
        );
        item.retained_instance_id = 0;
        item.consumed_instance_id = 0;
        item.consumed_schema = 0;
        item.consumed_serial = 13;
        item.consumed_uniforms_gen = 2;
        item.kind.draw_call_mut().unwrap().instance_dirty = false;
        assert!(!item.draw_consumption_complete(12));
        assert!(item.draw_consumption_complete(13));
        item.kind.draw_call_mut().unwrap().uniforms_gen = 3;
        assert!(
            !item.draw_consumption_complete(100),
            "a changed structure mask needs actual consumption"
        );
        item.retained_schema = 9;
        assert!(
            !item.retained_binding_ready(),
            "a replacement structure cannot interpret old instance bytes"
        );
        item.resident_schema = 9;
        assert!(
            item.retained_binding_ready(),
            "ordinary structure bytes also have a recording schema"
        );
    }

    /// The DL-1 lease: attaching a shared block is refused while its upload
    /// is pending and accepted once ready; the range must fit, the stride
    /// must match, and the item then draws exactly the attached slice.
    #[test]
    fn attach_shared_refuses_unready_blocks_and_leases_ready_ones() {
        use crate::draw_list::AttachError;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let list = DrawList::new(&mut cx);
        let mut call = test_draw_call(1);
        call.total_instance_slots = 4;
        cx.draw_lists[list.id()].draw_items.push_item(1, CxDrawKind::DrawCall(call));
        let block = cx
            .publish_instances(4, vec![1.0; 64].into(), crate::shared_instances::PublishHints::default())
            .expect("a 64-float block publishes");
        assert_eq!(
            cx.draw_lists.attach_shared(list.id(), 0, &block, 0, 16),
            Err(AttachError::NotReady),
            "an unready block is refused; the item keeps what it had"
        );
        assert!(cx.draw_lists[list.id()].draw_items[0].shared.is_none());
        block.receipt().mark_ready();
        assert_eq!(cx.draw_lists.attach_shared(list.id(), 0, &block, 0, 17), Err(AttachError::RangeOutOfBounds));
        assert_eq!(cx.draw_lists.attach_shared(list.id(), 0, &block, 4, 8), Ok(()));
        let item = &cx.draw_lists[list.id()].draw_items[0];
        assert_eq!(item.shared.as_ref().map(|(_, r)| r.clone()), Some(4..12));
        assert_eq!(item.instance_ranges, vec![4..12]);
        assert_eq!(item.retained_instance_count, 8);
        assert!(item.retained_instances.is_some(), "the adapter publication drives the old draw path");
        let mut ranges = Vec::<[u32; 2]>::new();
        item.draw_ranges(16, &mut ranges);
        assert_eq!(ranges, [[4, 8]], "a shared slice indexes the whole block from its first row");
        item.draw_ranges(10, &mut ranges);
        assert_eq!(ranges, [[4, 6]], "a shared slice ends at the last resident row");
        let stride_mismatch = cx
            .publish_instances(3, vec![1.0; 9].into(), crate::shared_instances::PublishHints::default())
            .unwrap();
        stride_mismatch.receipt().mark_ready();
        assert_eq!(cx.draw_lists.attach_shared(list.id(), 0, &stride_mismatch, 0, 3), Err(AttachError::StrideMismatch));
        assert!(cx.draw_lists.detach_shared(list.id(), 0));
        let item = &cx.draw_lists[list.id()].draw_items[0];
        assert!(item.shared.is_none() && item.retained_instance_count == 0 && item.instance_ranges.is_empty());
        assert!(item.retained_instances.is_none(), "detach releases the adapter publication");
        assert!(item.retained_upload_needed(), "the zero-byte immediate is collected, so the backend retires the buffer");
        assert!(!cx.draw_lists.detach_shared(list.id(), 0), "detaching twice is a no-op");

        let item = &mut cx.draw_lists[list.id()].draw_items[0];
        item.draw_ranges(0, &mut ranges);
        assert!(ranges.is_empty(), "zero resident rows clear the previous draw");
        item.instances = Some(vec![1.0; 64].into());
        let recorded_rows = item.instances.as_ref().unwrap().len() / 4;
        item.draw_ranges(recorded_rows as u32, &mut ranges);
        assert_eq!(ranges, [[0, 16]], "no ranges selects every recorded row");

        item.retained_instances = Some(block.retained());
        let resident_rows = block.count() as u32;
        item.retained_instance_count = 20;
        item.draw_ranges(resident_rows, &mut ranges);
        assert_eq!(ranges, [[0, 16]], "a default range cannot exceed the publication's resident rows");
        item.retained_instance_count = 5;
        item.draw_ranges(resident_rows, &mut ranges);
        assert_eq!(ranges, [[0, 5]], "a short count selects only the publication's prefix");
        item.instance_ranges = vec![0..1, 7..9, 2..2, 3..12];
        item.draw_ranges(resident_rows, &mut ranges);
        assert_eq!(ranges, [[0, 1], [3, 2]], "explicit ranges clamp to the count and drop empty spans");
        item.instance_ranges = vec![5..8];
        item.draw_ranges(resident_rows, &mut ranges);
        assert!(ranges.is_empty(), "a draw with every range past its count has no rows");

        cx.draw_lists.attach_shared(list.id(), 0, &block, 4, 8).unwrap();
        let items = &mut cx.draw_lists[list.id()].draw_items;
        items.suspend_retained(0);
        items[0].draw_ranges(resident_rows, &mut ranges);
        assert!(ranges.is_empty(), "suspension hides an attached slice even while its block is resident");
    }

    #[test]
    fn upload_collector_services_beyond_256_and_lower_priorities() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let root = DrawList::new(&mut cx);
        let mut children = Vec::new();
        for index in 0..900 {
            let child = DrawList::new(&mut cx);
            let list = &mut cx.draw_lists[child.id()];
            list.debug_id = crate::id!(atlas_code_file);
            list.upload_priority = (index % 3) as u8;
            let mut call = test_draw_call(1);
            call.total_instance_slots = 3;
            call.instance_dirty = true;
            list.draw_items.push_item(1, CxDrawKind::DrawCall(call));
            list.draw_items[0].instances = Some(vec![1.0; 3].into());
            cx.draw_lists[root.id()].append_sub_list(1, child.id());
            children.push(child);
        }
        // Frame ink is served whole every frame: all 900 dirty recordings
        // are requested in the first collection, no cap, no rotation.
        let requests = cx.pending_instance_uploads(root.id());
        assert_eq!(requests.len(), children.len(), "every owed immediate item is served in its frame");
        let seen: std::collections::HashSet<_> = requests.iter().map(|r| r.list).collect();
        cx.recycle_instance_uploads(root.id(), requests);
        assert_eq!(
            seen.len(),
            children.len(),
            "continuous higher-priority work must not strand later requests"
        );
        // A publication larger than the old frame cap is served in its frame:
        // the collector has no allowance, the copy is whole (contract §7).
        {
            use crate::retained_instances::{RetainedInstances, RetainedUploadBudget};
            let large = DrawList::new(&mut cx);
            cx.draw_lists[large.id()].debug_id = crate::id!(atlas_code_file);
            let mut call = test_draw_call(1);
            call.total_instance_slots = 16;
            let publication =
                RetainedInstances::new(16, vec![0.25; 6 * 1024 * 1024 / 4].into()).unwrap();
            let item = cx.draw_lists[large.id()]
                .draw_items
                .push_item(1, CxDrawKind::DrawCall(call));
            item.retained_instances = Some(publication.clone());
            item.retained_instance_count = publication.count();
            item.retained_upload_range = 0..publication.data().len();
            item.retained_schema = 7;
            cx.draw_lists.1.begin_frame(0);
            let requests = cx.pending_instance_uploads(large.id());
            assert_eq!(requests.len(), 1, "the oversized publication is served whole");
            let bytes = publication.byte_len();
            cx.draw_lists.1.copied(bytes, 64, std::time::Duration::ZERO);
            assert_eq!(cx.draw_lists.1.stats.bytes, bytes);
            let item = &mut cx.draw_lists[large.id()].draw_items[0];
            item.kind.draw_call_mut().unwrap().instance_dirty = false;
            item.instance_upload_pending = false;
            item.retained_instance_id = publication.id();
            item.resident_schema = 7;
            item.consumed_instance_id = publication.id();
            item.consumed_schema = 7;
            item.consumed_serial = 2;
            assert!(item.retained_consumption_complete(2));
            cx.recycle_instance_uploads(large.id(), requests);
            assert!(cx.pending_instance_uploads(large.id()).is_empty());
            cx.draw_lists.1 = RetainedUploadBudget::default();
        }
        let items = &mut cx.draw_lists[children[0].id()].draw_items;
        let counts = items.leaf_instance_counters().unwrap();
        assert_eq!(
            (counts.calls, counts.instances, counts.dirty_bytes),
            (1, 1, 12)
        );
        assert_eq!(items.leaf_instance_counters(), Some(counts));
        items[0].kind.draw_call_mut().unwrap().instance_dirty = false;
        assert_eq!(items.leaf_instance_counters().unwrap().dirty_bytes, 0);
        assert!(!items.leaf_instance_counters().unwrap().upload_pending);
        items[0].instance_upload_pending = true;
        assert!(
            items.leaf_instance_counters().unwrap().upload_pending,
            "a clean instance can still owe a backend copy"
        );
        items[0].instance_upload_pending = false;
        items[0].retained_instances = Some(
            crate::retained_instances::RetainedInstances::new(3, Arc::from([1.0, 2.0, 3.0]))
                .unwrap(),
        );
        items[0].retained_instance_count = 0;
        // Explicit prefetch remains schedulable with zero draw calls. Ordinary
        // hidden cache slots are covered by the no-upload regression above.
        items[0].retained_prefetched = true;
        items[0].retained_upload_range = 0..3;
        items[0].kind.draw_call_mut().unwrap().instance_dirty = true;
        let zero = items.leaf_instance_counters().unwrap();
        assert_eq!((zero.calls, zero.instances, zero.dirty_bytes), (0, 0, 12));
        let call = items[0].draw_call().unwrap();
        let mut vars = DrawVars {
            area: crate::area::Area::Empty,
            dyn_instance_start: 0,
            dyn_instance_slots: 0,
            options: Default::default(),
            append_group_id: 0,
            draw_shader_id: Some(call.draw_shader_id),
            own_shader_id: None,
            geometry_id: None,
            shader_gen: 0,
            shader_default: None,
            dyn_uniforms: call.dyn_uniforms.clone(),
            #[cfg(not(target_arch = "wasm32"))]
            storage_buffers: call.storage_buffers.clone(),
            texture_slots: call.texture_slots.clone(),
            uniform_buffer_slots: call.uniform_buffer_slots.clone(),
            dyn_instances_pad: Default::default(),
            dyn_instances: [0.0; crate::draw_vars::DRAW_CALL_DYN_INSTANCES],
        };
        vars.dyn_uniforms[0] += 1.0;
        items.update_retained_presentation(0, 0, &vars, 701);
        items.stamp_retained_schema(0, 701, false);
        assert_eq!(
            items.instance_counters.get(),
            Some(Ok(zero)),
            "uniform/schema changes must retain exact instance counters"
        );
        assert_eq!(items[0].draw_call().unwrap().uniforms_gen, 701);
        assert_ne!(
            items[0].consumed_uniforms_gen, 701,
            "a presentation update cannot fabricate backend consumption"
        );
        items.update_retained_presentation(0, 1, &vars, 702);
        assert!(
            items.instance_counters.get().is_none(),
            "a real retained-count change invalidates cached accounting"
        );
        let active = items.leaf_instance_counters().unwrap();
        assert_eq!(
            (active.calls, active.instances, active.dirty_bytes),
            (1, 1, 12)
        );
        items.clear();
        assert_eq!(
            items.leaf_instance_counters(),
            Some(DrawItemInstanceCounters::default())
        );
        items.push_item(2, CxDrawKind::SubList(root.id()));
        assert_eq!(items.leaf_instance_counters(), None);
        items[0].kind = CxDrawKind::Empty;
        assert_eq!(
            items.leaf_instance_counters(),
            Some(DrawItemInstanceCounters::default())
        );
        items[0].instances = Some(RecordingBuffer::new(RecordingBudget::new(0)));
        items[0].instances.as_mut().unwrap().reserve(4);
        assert!(items.leaf_instance_counters().unwrap().recording_refused);
        assert!(
            items.recording_refused(),
            "cached leaf proof retains ordinary refusal"
        );
        items[0].instances.as_mut().unwrap().clear();
        assert!(!items.leaf_instance_counters().unwrap().recording_refused);
        assert!(
            !items.recording_refused(),
            "real buffer mutation refreshes refusal proof"
        );
    }

    #[test]
    fn pooled_draw_call_gets_a_globally_unique_generation() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let first_list = DrawList::new(&mut cx);
        let first_id = first_list.id();
        let first_gen = cx.next_uniform_gen();
        cx.draw_lists[first_id]
            .draw_items
            .push_item(1, CxDrawKind::DrawCall(test_draw_call(first_gen)));

        drop(first_list);
        let reused_list = DrawList::new(&mut cx);
        let reused_id = reused_list.id();
        assert_eq!(first_id.index(), reused_id.index());
        assert_ne!(first_id.generation(), reused_id.generation());

        let recording_gen = cx.next_uniform_gen();
        let list_uniforms_gen = cx.next_uniform_gen();
        cx.draw_lists[reused_id].clear_draw_items(2, recording_gen, list_uniforms_gen);
        let second_gen = cx.next_uniform_gen();
        cx.draw_lists[reused_id]
            .draw_items
            .push_item(2, CxDrawKind::DrawCall(test_draw_call(second_gen)));

        let issued = [first_gen, recording_gen, list_uniforms_gen, second_gen];
        assert!(issued.iter().all(|gen| *gen != 0));
        let unique: HashSet<_> = issued.into_iter().collect();
        assert_eq!(unique.len(), issued.len());
        assert_eq!(
            cx.draw_lists[reused_id].draw_items[0]
                .kind
                .draw_call()
                .unwrap()
                .uniforms_gen,
            second_gen
        );
    }

    #[test]
    fn clear_draw_items_resets_uniform_upload_generations() {
        let mut draw_list = CxDrawList::default();
        draw_list.draw_items.push_item(1, CxDrawKind::DrawCall(test_draw_call(1)));
        draw_list.clear_draw_items(2, 5, 6);
        assert_eq!(draw_list.recording_gen, 5);
        assert_eq!(draw_list.uniforms_gen, 6);
    }
