    use super::*;

    #[test]
    fn machine_residency_pressure_has_fractional_hysteresis() {
        for physical in [8u64 << 30, 128u64 << 30] {
            let limit = retained_device_envelope(physical * 9 / 10, physical, true);
            assert_eq!(limit, physical as usize / 8);
            let mut budget = RetainedAllocationBudget::new(limit);
            assert_eq!(budget.pressure_high(), limit * 3 / 4);
            assert_eq!(budget.pressure_low(), limit * 5 / 8);
            let near = budget.reserve(limit * 11 / 16).unwrap();
            assert!(!budget.reclaim_needed(), "below 3/4 is a cache, not garbage");
            let crossing = budget.reserve(limit / 8).unwrap();
            assert!(budget.reclaim_needed());
            drop(crossing);
            budget.collect(0);
            assert!(budget.reclaim_needed(), "hold pressure through the hysteresis band");
            drop(near);
            budget.collect(0);
            assert!(!budget.reclaim_needed());
        }
    }

    #[test]
    fn append_publications_preserve_a_partially_copied_prefix() {
        let a = RetainedInstances::new(4, vec![1.0; 4096].into()).unwrap();
        let b = a.append(&[2.0; 1024]).unwrap();
        let c = b.append(&[3.0; 1024]).unwrap();
        let replacement = RetainedInstances::new(4, vec![9.0; 6144].into()).unwrap();
        let copied = 2048;
        assert!(b.can_continue_upload(a.id(), copied));
        assert!(c.can_continue_upload(a.id(), copied));
        assert!(c.can_continue_upload(b.id(), b.byte_len()));
        assert!(!a.can_continue_upload(b.id(), copied));
        assert!(!replacement.can_continue_upload(a.id(), copied));
        let mut destination = vec![0.0; c.data().len()];
        destination[..copied / 4].copy_from_slice(&a.data()[..copied / 4]);
        destination[copied / 4..].copy_from_slice(&c.data()[copied / 4..]);
        assert_eq!(destination.as_slice(), c.data());
    }

    #[test]
    fn fifty_mib_copies_are_bounded_complete_and_frame_shared() {
        let publication =
            RetainedInstances::new(16, vec![0.25; 50 * 1024 * 1024 / 4].into()).unwrap();
        let mut copied = vec![0.0; publication.data().len()];
        let mut budget = RetainedUploadBudget::default();
        let mut frames = 0;
        // The whole block is copied in the frame that owes it (contract §7):
        // one copy, complete, counted once. The bounded, frame-shared pacing
        // the old allowance provided is the producer's through the async
        // publication facility (`upload_pacing`, §8).
        {
            budget.begin_frame(frames);
            let bytes = publication.byte_len();
            let start = std::time::Instant::now();
            copied.copy_from_slice(publication.data());
            budget.copied(bytes, 64, start.elapsed());
            budget.begin_frame(frames);
            assert_eq!(budget.stats.bytes, bytes);
            assert_eq!(budget.stats.instances_uploaded * 64, budget.stats.bytes);
            frames += 1;
        }
        assert_eq!(frames, 1);
        assert_eq!(copied.as_slice(), publication.data());
        assert_eq!(budget.totals.bytes, publication.byte_len());
        assert_eq!(budget.max_frame_bytes, publication.byte_len());
        let mut short = RetainedUploadBudget::new(1024);
        short.begin_frame(99);
        assert!(short.retirement.admit(1024, short.limit));
        short.begin_frame(99);
        assert!(!short.retirement.admit(1, short.limit), "another pass cannot renew maintenance credit");
        short.begin_frame(100);
        assert!(short.retirement.admit(4096, short.limit), "indivisible oversized allocation must eventually retire");
        assert!(!short.retirement.admit(1, short.limit), "oversized allocation must run alone");
        assert_eq!(short.retirement.largest_unit, 4096);
        for frame in 0..2 {
            short.begin_frame(frame);
            for _ in 0..4 {
                short.copied(64, 64, std::time::Duration::from_nanos(250));
            }
            assert_eq!(
                short.stats.install_us, 1,
                "count every short copy before rounding"
            );
            assert_eq!(short.totals.install_us, frame + 1);
        }
        let mut allocations = RetainedAllocationBudget::new(128);
        let first = allocations.reserve(128).unwrap();
        let spare = first.clone();
        first.submitted(7);
        assert!(allocations.reserve(1).is_none());
        assert!(
            allocations.reclaim_needed(),
            "a refused allocation must request spare reclamation"
        );
        drop(first);
        allocations.collect(7);
        assert_eq!(
            allocations.bytes(),
            128,
            "a spare still owns physical capacity"
        );
        drop(spare);
        allocations.collect(6);
        assert_eq!(
            allocations.bytes(),
            128,
            "command completion gates physical retirement"
        );
        allocations.collect(7);
        assert_eq!(allocations.bytes(), 0);
        assert!(
            !allocations.reclaim_needed(),
            "recovery ends pressure without raising the budget"
        );
        let mut stalled = RetainedUploadBudget::new(4 << 20);
        stalled.begin_frame(0);
        stalled.pending_bytes = 6 << 20;
        stalled.begin_frame(1);
        assert_eq!(stalled.upload_pending_max, 6 << 20);
        assert_eq!(stalled.starved_frames, 1);
        stalled.begin_frame(1);
        assert_eq!(
            stalled.starved_frames, 1,
            "multiple passes do not count a frame twice"
        );
        stalled.pending_bytes = 2 << 20;
        stalled.copied(4 << 20, 64, std::time::Duration::ZERO);
        stalled.begin_frame(2);
        assert_eq!(
            stalled.starved_frames, 1,
            "a partial copy makes real progress"
        );
        let cpu = crate::recording_buffer::RecordingBudget::new(128);
        let mut recording =
            crate::recording_buffer::RecordingBuffer::with_capacity_in(16, cpu.clone());
        recording.extend_from_slice(&[1.0; 16]);
        assert_eq!(cpu.bytes(), 64);
        recording.extend_from_slice(&[2.0; 16]);
        assert!(
            recording.refused(),
            "replacement admission includes the live old capacity"
        );
        assert_eq!(
            recording.len(),
            16,
            "refusal preserves the previous recording bytes"
        );
        assert_eq!(cpu.refusals(), 1);
        assert_eq!(cpu.refusal_reasons(), [1, 0, 0]);
        assert_eq!(cpu.last_refusal(), (128, 64));
        let empty = cpu
            .reserve(0)
            .expect("an empty retained link does not contend for capacity");
        drop(empty);
        assert_eq!(cpu.refusals(), cpu.refusal_reasons().iter().sum());
        recording.clear();
        assert_eq!(
            cpu.bytes(),
            64,
            "clearing length does not free backing capacity"
        );
        drop(recording);
        assert_eq!(
            cpu.bytes(),
            0,
            "retirement releases the charge with the buffer"
        );
        let recording = crate::recording_buffer::RecordingBuffer::with_capacity_in(32, cpu.clone());
        assert!(!recording.refused());
        assert_eq!(cpu.bytes(), 128);
        drop(recording);
        let replacement = allocations.reserve(128).unwrap();
        let ui_reader = std::rc::Rc::new(());
        let storage = vec![ui_reader.clone(); 1024];
        let empty = crate::recording_buffer::EmptyAllocation::from_vec(storage);
        assert_eq!(
            std::rc::Rc::strong_count(&ui_reader),
            1,
            "UI-only elements are destroyed before their allocation leaves the UI"
        );
        std::thread::spawn(move || drop(empty)).join().unwrap();
        drop(crate::recording_buffer::EmptyAllocation::from_vec(vec![
            ();
            1024
        ]));
        drop(crate::recording_buffer::EmptyAllocation::from_vec(
            Vec::<u8>::new(),
        ));
        assert_eq!(
            allocations.bytes(),
            128,
            "capacity recovery admits the replacement"
        );
        drop(replacement);
        allocations.collect(7);
        assert_eq!(allocations.bytes(), 0);
        let capacity = u64::from(u32::MAX) + 1;
        let charge = allocations.reserve_physical(capacity);
        let charged = allocations.physical_bytes();
        drop(charge);
        allocations.collect(7);
        assert_eq!((charged, allocations.physical_bytes()), (capacity, 0), "a 4 GiB backing is charged and released exactly");
        allocations.set_limit(1024);
        for _ in 0..1024 {
            drop(allocations.reserve(1).unwrap());
        }
        allocations.collect(7);
        assert_eq!(
            allocations.bytes(),
            0,
            "a collection with every record released covers the whole ring"
        );
    }

    /// A redraw retires one record per drawn item, every frame. A collector
    /// that serviced 64 records a call fell behind at 65 items a frame, and
    /// the budget then refused uploads for garbage it had not looked at yet.
    #[test]
    fn a_collection_frees_every_retired_allocation_the_gpu_is_done_with() {
        let mut allocations = RetainedAllocationBudget::new(4096);
        let held = allocations.reserve(1).unwrap();
        held.submitted(3);
        for _ in 0..1024 {
            let charge = allocations.reserve(1).unwrap();
            charge.submitted(3);
            drop(charge);
        }
        assert_eq!(allocations.bytes(), 1025);
        allocations.collect(2);
        assert_eq!(
            allocations.bytes(),
            1025,
            "command completion still gates every retirement"
        );
        allocations.collect(3);
        assert_eq!(allocations.bytes(), 1, "one collection frees all 1024");
        assert_eq!(allocations.record_count(), 1, "the held record survives the sweep");
        drop(held);
        allocations.collect(3);
        assert_eq!(allocations.record_count(), 0);
    }

    /// The worker inventory of freed records is bounded; when it is full the
    /// collector frees on this thread rather than stop. A record is a few
    /// words with no payload, so that costs nothing — and a collector that
    /// stopped left the budget counting garbage until nothing could upload.
    #[test]
    fn a_full_disposal_inventory_never_stops_freeing() {
        let mut allocations = RetainedAllocationBudget::new(usize::MAX);
        let capacity = allocations.metadata_disposals_capacity();
        for _ in 0..capacity + 64 {
            drop(allocations.reserve(1).unwrap());
        }
        for _ in 0..capacity / 64 + 2 {
            allocations.collect(0);
        }
        assert_eq!(
            allocations.metadata_disposals_len(),
            capacity,
            "the worker inventory is full"
        );
        assert_eq!(allocations.bytes(), 0, "the overflow is freed here, not retained");
        assert_eq!(allocations.record_count(), 0);
        while allocations.take_metadata_disposal().is_some() {}
        drop(allocations.reserve(1).unwrap());
        allocations.collect(0);
        assert_eq!(allocations.metadata_disposals_len(), 1, "with room, disposal goes to the workers again");
        assert_eq!(allocations.bytes(), 0);
    }

    /// The visit budget follows the producer. A redraw retiring 200 records
    /// a frame, three times the old cap of 64, among 4096 live records:
    /// the garbage in the ring stays a few frames deep for the whole run,
    /// and is gone a few calls after the producer stops. The cap of 64
    /// spent the whole run on the live records ahead of its cursor and
    /// freed nothing.
    #[test]
    fn a_collection_keeps_up_with_a_producer_past_the_old_cap() {
        let mut allocations = RetainedAllocationBudget::new(usize::MAX);
        let live: Vec<_> = (0..4096).map(|_| allocations.reserve(1).unwrap()).collect();
        let mut peak = 0;
        for _ in 0..40 {
            for _ in 0..200 {
                let charge = allocations.reserve(1).unwrap();
                charge.submitted(1);
                drop(charge);
            }
            allocations.collect(1);
            peak = peak.max(allocations.bytes() - live.len());
        }
        assert!(peak <= 3 * 200, "garbage stays a few frames deep, not the run's: {peak}");
        let mut calls = 0;
        while allocations.bytes() != live.len() {
            allocations.collect(1);
            calls += 1;
            assert!(calls <= 4, "{} records still counted after {calls} calls", allocations.bytes() - live.len());
        }
        assert_eq!(allocations.record_count(), live.len());
        let (freed, inline_drops) = allocations.take_collection_counts();
        assert_eq!(freed, 40 * 200, "every retired record was freed once");
        assert_eq!(freed - inline_drops, allocations.metadata_disposals_len(), "the rest went to the workers");
        assert_eq!(allocations.take_collection_counts(), (0, 0), "the counts are taken");
        drop(live);
    }
