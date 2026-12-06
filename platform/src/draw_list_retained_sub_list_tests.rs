    use super::*;

    /// A pressure eviction detaches an item's GPU backing; the list's cached
    /// "nothing to upload here" proofs (`clean_leaf`, the exact counters) must
    /// fall with it, or the collector skips the leaf and the item is never
    /// uploaded again until the list happens to re-record (a hole that only a
    /// re-record could end — the Source Library wall, 2026-09-11).
    #[test]
    fn a_pressure_eviction_drops_the_leafs_clean_proofs() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let list = DrawList::new(&mut cx);
        let retained =
            crate::retained_instances::RetainedInstances::new(4, vec![1.0; 64].into()).unwrap();
        let item = cx.draw_lists[list.id()].draw_items.push_item(1, CxDrawKind::Empty);
        item.retained_instances = Some(retained);
        item.retained_instance_count = 16;
        let items = &cx.draw_lists[list.id()].draw_items;
        items.clean_leaf.set(true);
        items.instance_counters.set(Some(Ok(DrawItemInstanceCounters {
            calls: 1, instances: 16, dirty_instances: 0, dirty_bytes: 0,
            upload_pending: false, recording_refused: false,
        })));
        cx.draw_lists.evict_retained_item(list.id(), 0);
        let items = &cx.draw_lists[list.id()].draw_items;
        assert!(!items.clean_leaf.get(), "an evicted item is collectable again");
        assert!(items.instance_counters.get().is_none(), "the exact counters no longer prove anything");
        assert!(items[0].retained_gpu_evicted && items[0].instance_upload_pending);
        assert!(items[0].retained_upload_needed());
    }

    /// Re-recording a slot with the publication its producer still holds
    /// queues nothing for retirement. Only the last lease of a superseded
    /// publication, or of one left in a spare slot, is queued (every
    /// re-recorded lease was, which pinned superseded ones behind them).
    #[test]
    fn re_recorded_publications_queue_only_their_last_lease() {
        use crate::retained_instances::RetainedInstances;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let list = DrawList::new(&mut cx);
        let kept = RetainedInstances::new(4, vec![1.0; 16].into()).unwrap();
        for _ in 0..8 {
            let items = &mut cx.draw_lists[list.id()].draw_items;
            items.clear();
            items.push_item(1, CxDrawKind::Empty).retained_instances = Some(kept.clone());
            items.push_item(1, CxDrawKind::Empty).retained_instances =
                Some(RetainedInstances::new(4, vec![2.0; 16].into()).unwrap());
            items.finish_recording();
        }
        let queued = |cx: &Cx| cx.draw_lists.3.values.borrow().iter().map(|p| p.data()[0]).collect::<Vec<_>>();
        assert_eq!(queued(&cx), vec![2.0; 7], "seven superseded publications, never the kept one");
        assert_eq!(kept.readers(), 2, "the producer and the slot");
        let items = &mut cx.draw_lists[list.id()].draw_items;
        items.clear();
        items.push_item(1, CxDrawKind::Empty).retained_instances = Some(kept.clone());
        items.finish_recording();
        assert!(cx.draw_lists[list.id()].draw_items.buffer[1].retained_instances.is_none());
        assert_eq!(queued(&cx), vec![2.0; 8], "the spare slot's publication is queued too");
        assert_eq!(kept.readers(), 2);
    }

    /// The retained-sub-list contract: a parent list may keep naming a child
    /// list that its owner dropped (a map tile evicted at event time, a hidden
    /// page). The dropped id stays dead — before AND after the pool hands its
    /// slot to a new list, whose id differs by generation — and every tree
    /// walk skips it rather than landing on whatever list now holds the slot.
    #[test]
    fn a_dropped_sub_list_stays_dead_across_slot_reuse() {
        let accounting = RecordingBudget::new(32);
        let refused = DrawListRecordingStorage::with_instance_capacity_in(2, 256, &accounting);
        assert!(
            refused.refused(),
            "admission precedes recording-package allocation"
        );
        assert_eq!(accounting.bytes(), 0);
        accounting.configure(1024 * 1024);
        let prepared = DrawListRecordingStorage::with_instance_capacity_in(2, 256, &accounting);
        assert!(!prepared.refused());
        assert!(
            accounting.bytes() > 2 * 256 * 4,
            "metadata and float capacities share the credit account"
        );
        drop(prepared);
        assert_eq!(accounting.bytes(), 0);
        {
            let mut warm = Cx::new(Box::new(|_, _| {}));
            warm.draw_lists.1.recordings = accounting.clone();
            let mut storage =
                DrawListRecordingStorage::with_instance_capacity_in(2, 256, &accounting);
            let first = DrawList::new_detached_prepared(&mut warm, &mut storage).unwrap();
            let id = first.id();
            drop(first);
            drop(storage);
            let charged = accounting.bytes();
            accounting.configure(charged);
            let mut refused =
                DrawListRecordingStorage::with_instance_capacity_in(2, 256, &accounting);
            assert!(refused.refused());
            let reused = DrawList::new_detached_prepared(&mut warm, &mut refused)
                .expect("capacity refusal still permits already-charged warm recording slots");
            assert_eq!(reused.id().index(), id.index());
            assert_ne!(reused.id().generation(), id.generation());
            assert_eq!(
                accounting.bytes(),
                charged,
                "warm reuse requires no replacement package"
            );
        }
        assert_eq!(accounting.bytes(), 0);
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let parent = DrawList::new(&mut cx);
        let child = DrawList::new(&mut cx);
        let child_id = child.id();
        cx.draw_lists[parent.id()].draw_items.clear();
        cx.draw_lists[parent.id()].append_sub_list(1, child_id);
        assert_eq!(
            cx.draw_lists[parent.id()].draw_items.child_inventory(),
            Some([child_id].as_slice())
        );
        cx.draw_lists[parent.id()]
            .draw_items
            .record_consumption(0, 1);
        assert_eq!(
            cx.draw_lists[parent.id()].draw_items.child_inventory(),
            Some([child_id].as_slice()),
            "backend consumption must preserve the retained child inventory"
        );
        assert!(!cx.draw_lists.is_id_freed(child_id));
        assert!(cx
            .attached_draw_lists_from([parent.id()])
            .contains(&child_id));

        drop(child);
        assert!(cx.draw_lists.is_id_freed(child_id));
        assert!(
            cx.draw_lists.checked_index(child_id).is_some(),
            "slot kept until reuse"
        );
        assert!(!cx
            .attached_draw_lists_from([parent.id()])
            .contains(&child_id));

        let reused = DrawList::new(&mut cx);
        assert_eq!(
            reused.id().index(),
            child_id.index(),
            "the freed slot is reused"
        );
        assert_ne!(reused.id().generation(), child_id.generation());
        assert!(cx.draw_lists.is_id_freed(child_id));
        assert!(cx.draw_lists.checked_index(child_id).is_none());
        assert!(!cx.draw_lists.is_id_freed(reused.id()));
        let attached = cx.attached_draw_lists_from([parent.id()]);
        assert!(attached.contains(&parent.id()));
        assert!(!attached.contains(&child_id));
        assert!(
            !attached.contains(&reused.id()),
            "the stale entry must not reach the new list"
        );
        let retained =
            crate::retained_instances::RetainedInstances::new(4, vec![1.0; 4096].into()).unwrap();
        let weak = retained.downgrade();
        cx.draw_lists[reused.id()]
            .draw_items
            .push_item(1, CxDrawKind::Empty)
            .retained_instances = Some(retained);
        // Two multi-slot hosts can disappear on each atlas frame. Retirement
        // drains this backlog in bounded per-frame slices.
        for _ in 1..8192 {
            cx.draw_lists[reused.id()]
                .draw_items
                .push_item(1, CxDrawKind::Empty);
        }
        let retired_id = reused.id();
        let backend =
            crate::retained_instances::RetainedInstances::new(4, vec![2.0; 4096].into()).unwrap();
        let backend_weak = backend.downgrade();
        let mut backend_slots = std::collections::HashMap::from([((retired_id, 0), backend)]);
        drop(reused);
        let pool = cx.task_pool();
        // How many frames this takes is not checked: a frame's slice is cut at
        // 200 us of work and waits on the pool's workers, so the count follows
        // the machine's speed and load. The bound only catches a backlog that
        // never drains (every working frame retires at least one item).
        for frame in 0..16_384 {
            let pending = cx
                .draw_lists
                .retire_free_items_with_ids(&pool, frame, |id, item, _| {
                    backend_slots.remove(&(id, item))
                });
            if !pending {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(
            weak.live_bytes(),
            0,
            "free slots release independent CPU recordings through retirement"
        );
        assert!(
            !cx.draw_lists.has_pending_instance_retirements(),
            "the retirement backlog must drain: workers={} allocations={} freed={} pool={}",
            cx.draw_lists.1.retirements.load(Ordering::Acquire),
            cx.draw_lists.1.allocations.has_pending_retirements(), cx.draw_lists.0.has_pending_retirements(), pool.summary()
        );
        assert!(
            backend_slots.is_empty(),
            "the exact freed backend item is detached"
        );
        assert_eq!(
            backend_weak.live_bytes(),
            0,
            "backend copies retire with their CPU recordings"
        );
        assert!(
            !cx.draw_lists.is_id_freed(parent.id()),
            "live demand is never retired"
        );
        let mut restored_storage = DrawListRecordingStorage::with_instance_capacity_in(
            1,
            1024,
            &cx.draw_lists.1.recordings,
        );
        let restored = DrawList::new_detached_prepared(&mut cx, &mut restored_storage).unwrap();
        assert_eq!(restored.id().index(), retired_id.index());
        assert!(
            cx.draw_lists[restored.id()]
                .draw_items
                .first_instance_buffer_capacity()
                >= 1024,
            "warm metadata must adopt worker-prepared instance capacity after retirement"
        );
        let old_publication =
            crate::retained_instances::RetainedInstances::new(4, vec![3.0; 4096].into()).unwrap();
        let old_weak = old_publication.downgrade();
        cx.draw_lists[restored.id()].draw_items.clear();
        cx.draw_lists[restored.id()]
            .draw_items
            .push_item(1, CxDrawKind::Empty)
            .retained_instances = Some(old_publication);
        cx.draw_lists[restored.id()].draw_items.clear();
        cx.draw_lists[restored.id()]
            .draw_items
            .push_item(2, CxDrawKind::Empty);
        assert_ne!(
            old_weak.live_bytes(),
            0,
            "re-recording must hand off the last old publication before disposing it"
        );
        for frame in 100..200 {
            if !cx.draw_lists.retire_free_items(&pool, frame, |_| ()) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(
            old_weak.live_bytes(),
            0,
            "old live-list publications also retire on worker service"
        );
    }
