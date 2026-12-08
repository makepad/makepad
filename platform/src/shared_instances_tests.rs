    use super::*;

    fn registry() -> (Publications, Arc<FrameSerials>) {
        let serials = Arc::new(FrameSerials::default());
        (Publications::new(serials.clone()), serials)
    }

    #[test]
    fn ids_are_context_owned_and_never_static() {
        let (a, _) = registry();
        let (b, _) = registry();
        let pa = a.publish(2, vec![0.0; 4].into(), PublishHints::default()).unwrap();
        let pb = b.publish(2, vec![0.0; 4].into(), PublishHints::default()).unwrap();
        assert_eq!(pa.id(), 1);
        assert_eq!(pb.id(), 1, "a second context starts its own id space");
        assert!(!a.ids().same_source(&b.ids()));
        let worker_ids = a.ids();
        assert_eq!(worker_ids.next(), 2, "workers mint from the context's source");
        assert_eq!(a.publish(2, vec![0.0; 2].into(), PublishHints::default()).unwrap().id(), 3);
    }

    #[test]
    fn stride_and_slice_are_validated_at_publish() {
        let (r, _) = registry();
        assert_eq!(
            r.publish(3, vec![0.0; 4].into(), PublishHints::default()).err(),
            Some(PublishError::InvalidStride)
        );
        assert_eq!(
            r.publish(0, vec![0.0; 4].into(), PublishHints::default()).err(),
            Some(PublishError::InvalidStride)
        );
        assert_eq!(
            r.publish(2, Vec::<f32>::new().into(), PublishHints::default()).err(),
            Some(PublishError::Empty)
        );
        let block = r.publish(2, vec![0.0; 8].into(), PublishHints::default()).unwrap();
        assert_eq!(block.count(), 4);
        assert_eq!(block.slice(1, 3), Some(1..4));
        assert_eq!(block.slice(4, 0), Some(4..4));
        assert_eq!(block.slice(3, 2), None);
        assert_eq!(block.byte_len(), 32);
    }

    #[test]
    fn receipt_phases_only_move_forward() {
        let (r, serials) = registry();
        let block = r.publish(1, vec![1.0; 3].into(), PublishHints::default()).unwrap();
        let receipt = block.receipt();
        assert_eq!(receipt.phase(), ReceiptPhase::Pending);
        assert!(!receipt.draw_complete());
        receipt.mark_ready();
        assert_eq!(receipt.phase(), ReceiptPhase::Ready);
        let s1 = serials.submit();
        receipt.mark_encoded(s1);
        assert_eq!(receipt.phase(), ReceiptPhase::Encoded { serial: s1 });
        assert!(!receipt.draw_complete(), "encoded is not submitted");
        receipt.mark_submitted(s1, 7);
        assert_eq!(receipt.encoded_serial(), s1);
        assert_eq!(receipt.phase(), ReceiptPhase::Submitted { serial: s1 });
        assert_eq!(receipt.binding_revision(), 7);
        let s2 = serials.submit();
        receipt.mark_submitted(s2, 8);
        receipt.mark_submitted(s1, 9); // a late, older submission never regresses the serial
        assert_eq!(receipt.submitted_serial(), s2);
        assert_eq!(receipt.binding_revision(), 8, "the revision follows the newest serial");
        serials.complete(s1);
        assert!(!receipt.draw_complete(), "the newer submission is still in flight");
        serials.complete(s2);
        assert!(receipt.draw_complete());
        assert_eq!(receipt.phase(), ReceiptPhase::Complete);
        assert!(!receipt.retire_complete(), "complete but alive: the backing stays");
        assert!(!receipt.released());
    }

    #[test]
    fn retire_complete_is_refused_while_a_reference_lives() {
        let (r, serials) = registry();
        let block = r.publish(1, vec![0.0; 4].into(), PublishHints::default()).unwrap();
        let receipt = block.receipt();
        receipt.mark_ready();
        assert!(!receipt.retire_complete(), "ready, never drawn, alive");
        let s = serials.submit();
        receipt.mark_submitted(s, 1);
        serials.complete(s);
        assert!(receipt.draw_complete());
        assert!(!receipt.retire_complete(), "complete but still referenced");
        assert_eq!(r.accounting().charged, 16);
        drop(block);
        assert!(receipt.dropped());
        assert!(receipt.retire_complete(), "dropped and complete: released");
        let a = r.accounting();
        assert_eq!((a.charged, a.pending_retirement, a.live), (0, 0, 0));
    }

    #[test]
    fn a_dropped_never_submitted_block_retires_and_reports_complete() {
        let (r, _) = registry();
        let block = r.publish_ready(1, vec![0.0; 4].into(), PublishHints::default()).unwrap();
        let receipt = block.receipt();
        let id = block.id();
        assert_eq!(receipt.phase(), ReceiptPhase::Ready);
        assert!(!receipt.draw_complete(), "alive: a draw may still come");
        drop(block);
        assert!(receipt.draw_complete(), "nothing read it and nothing will");
        assert_eq!(receipt.phase(), ReceiptPhase::Complete);
        let mut retired = Vec::new();
        r.drain_retired(&mut retired);
        assert_eq!(retired.iter().map(|(id, _)| *id).collect::<Vec<_>>(), vec![id]);
        assert_eq!(r.accounting().pending_retirement, 16);
        assert!(retired[0].1.retire_complete(), "the drained receipt answers for the block");
        assert!(receipt.retire_complete(), "and the release is idempotent");
        assert_eq!(receipt.phase(), ReceiptPhase::Released);
        assert_eq!(r.accounting().pending_retirement, 0);
        retired.clear();
        r.drain_retired(&mut retired);
        assert!(retired.is_empty(), "each drop is named once");
    }

    #[test]
    fn a_backend_without_backings_releases_dropped_blocks_from_its_poll() {
        let (r, serials) = registry();
        let never_read = r.publish_ready(1, vec![0.0; 4].into(), PublishHints::default()).unwrap();
        let read = r.publish_ready(1, vec![0.0; 4].into(), PublishHints::default()).unwrap();
        let s = serials.submit();
        read.receipt().mark_submitted(s, 1);
        drop(never_read);
        drop(read);
        assert_eq!(r.accounting().pending_retirement, 32, "both dropped, both still on the books");
        assert_eq!(r.retire_without_backing(), 1, "the never-read block goes at once");
        assert_eq!(r.accounting().pending_retirement, 16, "the read block waits for its reader");
        assert_eq!(r.retire_without_backing(), 0, "still reading");
        serials.complete(s);
        assert_eq!(r.retire_without_backing(), 1, "completed: released");
        assert_eq!(r.accounting().pending_retirement, 0);
        assert_eq!(r.retire_without_backing(), 0, "each drop is released once");
    }

    #[test]
    fn a_failed_block_releases_while_alive_and_its_drop_releases_nothing_twice() {
        let (r, _) = registry();
        let block = r.publish(1, vec![0.0; 8].into(), PublishHints::default()).unwrap();
        let receipt = block.receipt();
        receipt.mark_failed();
        assert_eq!(receipt.phase(), ReceiptPhase::Failed);
        receipt.mark_ready();
        assert!(!receipt.upload_ready(), "failed is terminal: ready never makes it drawable");
        assert!(receipt.retire_complete(), "a failed backing may go while references live");
        let a = r.accounting();
        assert_eq!((a.charged, a.pending_retirement, a.live), (0, 0, 1));
        assert_eq!(receipt.phase(), ReceiptPhase::Released);
        drop(block);
        let a = r.accounting();
        assert_eq!((a.charged, a.pending_retirement, a.live), (0, 0, 0), "no double release");
        let mut retired = Vec::new();
        r.drain_retired(&mut retired);
        assert!(retired.is_empty(), "a released block is not owed to the backend");
    }

    #[test]
    fn mark_failed_is_a_no_op_once_released() {
        let (r, serials) = registry();
        let block = r.publish_ready(1, vec![0.0; 2].into(), PublishHints::default()).unwrap();
        let receipt = block.receipt();
        let s = serials.submit();
        receipt.mark_submitted(s, 1);
        serials.complete(s);
        drop(block);
        assert!(receipt.retire_complete());
        receipt.mark_failed();
        assert!(!receipt.failed());
        assert_eq!(receipt.phase(), ReceiptPhase::Released, "phases only move forward");
    }

    #[test]
    fn a_re_encode_after_submission_reports_encoded() {
        let (r, serials) = registry();
        let block = r.publish_ready(1, vec![0.0; 2].into(), PublishHints::default()).unwrap();
        let receipt = block.receipt();
        let s1 = serials.submit();
        receipt.mark_submitted(s1, 1);
        let s2 = serials.submit();
        receipt.mark_encoded(s2);
        assert_eq!(receipt.phase(), ReceiptPhase::Encoded { serial: s2 });
        serials.complete(s1);
        assert_eq!(receipt.phase(), ReceiptPhase::Encoded { serial: s2 }, "an encoded, uncommitted draw keeps the block in use");
        receipt.mark_submitted(s2, 2);
        serials.complete(s2);
        assert_eq!(receipt.phase(), ReceiptPhase::Complete);
    }

    #[test]
    fn hints_and_readers_round_trip() {
        let (r, _) = registry();
        let hints = PublishHints { order: 7, keep: 3, partial_ok: true };
        let block = r.publish_ready(2, vec![0.0; 4].into(), hints).unwrap();
        assert_eq!(block.hints(), hints);
        assert!(block.receipt().upload_ready(), "publish_ready starts Ready");
        assert_eq!(block.readers(), 1);
        let item = block.clone();
        assert_eq!(block.readers(), 2, "a draw item's reference is a reader");
        let weak = block.downgrade();
        assert_eq!(block.readers(), 2, "weak references are not readers");
        drop(item);
        assert_eq!(block.readers(), 1);
        assert_eq!(weak.live_bytes(), 16);
    }

    #[test]
    fn concurrent_publishes_never_exceed_the_envelope() {
        let (r, _) = registry();
        r.set_envelope(1000);
        let r = Arc::new(r);
        let workers: Vec<_> = (0..4)
            .map(|_| {
                let r = r.clone();
                std::thread::spawn(move || {
                    (0..40)
                        .filter_map(|_| r.publish(1, vec![0.0; 10].into(), PublishHints::default()).ok())
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let held: Vec<Vec<SharedInstances>> = workers.into_iter().map(|w| w.join().unwrap()).collect();
        let admitted: usize = held.iter().map(|v| v.len()).sum();
        assert_eq!(admitted, 25, "exactly the envelope's worth of 40-byte blocks");
        assert_eq!(r.accounting().charged, 1000);
        drop(held);
        assert_eq!(r.accounting().charged, 0);
        assert_eq!(r.accounting().pending_retirement, 1000);
    }

    #[test]
    fn the_backend_observation_feeds_backpressure() {
        let (r, _) = registry();
        assert_eq!(r.last_observation(), UploadObservation::default());
        let observed = UploadObservation { bytes: 3 << 20, copy_ns: 250_000 };
        r.record_observation(observed);
        assert_eq!(r.last_observation(), observed);
        assert_eq!(r.backpressure(10).observed, observed);
        r.record_observation(UploadObservation { bytes: usize::MAX, copy_ns: u64::MAX });
        assert_eq!(
            r.last_observation(),
            UploadObservation { bytes: u32::MAX as usize, copy_ns: u32::MAX as u64 },
            "saturated, never torn"
        );
    }

    #[test]
    fn retirement_waits_for_completion_and_releases_the_charge_once() {
        let (r, serials) = registry();
        r.set_envelope(1024);
        let block = r.publish(1, vec![0.0; 16].into(), PublishHints::default()).unwrap();
        let receipt = block.receipt();
        assert_eq!(r.accounting().charged, 64);
        receipt.mark_ready();
        let s = serials.submit();
        receipt.mark_submitted(s, 1);
        drop(block);
        let a = r.accounting();
        assert_eq!((a.charged, a.pending_retirement, a.live), (0, 64, 0), "a dropped block stays charged as pending until released");
        assert!(!receipt.retire_complete(), "still read by an incomplete submission");
        assert_eq!(r.accounting().pending_retirement, 64);
        serials.complete(s);
        assert!(receipt.retire_complete());
        assert!(receipt.retire_complete(), "idempotent");
        let a = r.accounting();
        assert_eq!((a.charged, a.pending_retirement), (0, 0));
        assert_eq!(receipt.phase(), ReceiptPhase::Released);
    }

    #[test]
    fn no_room_refuses_with_the_accounting_and_never_evicts() {
        let (r, _) = registry();
        r.set_envelope(100);
        let a = r.publish(1, vec![0.0; 20].into(), PublishHints::default()).unwrap(); // 80 B
        let err = r.publish(1, vec![0.0; 10].into(), PublishHints::default()).err(); // 40 B
        assert_eq!(
            err,
            Some(PublishError::NoRoom {
                requested: 40,
                charged: 80,
                pending_retirement: 0,
                envelope: 100
            })
        );
        drop(a);
        // The dropped block's charge is pending until the backend releases it:
        // room does not appear by dropping alone.
        assert!(matches!(
            r.publish(1, vec![0.0; 10].into(), PublishHints::default()).err(),
            Some(PublishError::NoRoom { pending_retirement: 80, .. })
        ));
        let weak_alive = r.publish(1, vec![0.0; 5].into(), PublishHints::default()).unwrap();
        let weak = weak_alive.downgrade();
        assert_eq!(weak.live_bytes(), 20);
        drop(weak_alive);
        assert_eq!(weak.live_bytes(), 0);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn unknown_envelope_refuses_nothing() {
        let (r, _) = registry();
        assert_eq!(r.envelope(), 0);
        let big = r.publish(1, vec![0.0; 1 << 20].into(), PublishHints::default());
        assert!(big.is_ok());
        assert_eq!(r.accounting().charged, 4 << 20);
    }

    #[test]
    fn leases_reuse_only_after_completion() {
        let (_, serials) = registry();
        let mut leases = FrameLeases::new(serials.clone());
        let l1 = leases.lease(serials.submit());
        let l2 = leases.lease(serials.submit());
        assert_eq!(leases.tail(), Some(l1));
        assert!(!leases.reusable(l1) && !leases.reusable(l2));
        serials.complete(l1.serial);
        assert!(leases.reusable(l1) && !leases.reusable(l2));
        assert_eq!(leases.collect(), 1);
        assert_eq!(leases.tail(), Some(l2));
        serials.complete(l2.serial);
        assert_eq!(leases.collect(), 1);
        assert_eq!((leases.outstanding(), leases.tail()), (0, None));
    }

    #[test]
    fn pacing_is_derived_from_room_and_the_observed_copy_rate() {
        let (r, _) = registry();
        r.set_envelope(1000);
        let _held = r.publish(1, vec![0.0; 100].into(), PublishHints::default()).unwrap(); // 400 B
        let bp = r.backpressure(1_000_000);
        assert_eq!(bp.room(), 600);
        assert_eq!(upload_pacing(&bp), 600, "no observation: the room bounds the frame");
        // 1 MiB copied in 1 ms; 100 µs remaining fits 1 MiB / 10, capped by the room.
        r.record_observation(UploadObservation { bytes: 1 << 20, copy_ns: 1_000_000 });
        let bp = r.backpressure(100_000);
        assert_eq!(upload_pacing(&bp), 600);
        r.set_envelope(1 << 30);
        let bp = r.backpressure(100_000);
        let fits = (1usize << 20) / 10;
        assert!((fits - 2..=fits + 2).contains(&upload_pacing(&bp)), "{}", upload_pacing(&bp));
        let bp = r.backpressure(0);
        assert_eq!(upload_pacing(&bp), 0, "no frame time left: nothing is admitted");
    }

    #[test]
    fn the_adapter_keeps_the_payload_and_stride() {
        let (r, _) = registry();
        let block = r.publish_ready(2, vec![1.0, 2.0, 3.0, 4.0].into(), PublishHints::default()).unwrap();
        assert!(block.receipt().upload_ready());
        assert!(!block.receipt().adapter_owned());
        let old = block.retained();
        assert!(block.receipt().adapter_owned());
        assert_eq!(old.slots(), 2);
        assert_eq!(old.data(), block.data());
        assert_eq!(old.count(), block.count());
    }

    #[test]
    fn the_adapter_is_idempotent_and_releases_its_charge_on_drop() {
        let (r, _) = registry();
        r.set_envelope(1024);
        let block = r.publish_ready(1, vec![0.0; 8].into(), PublishHints::default()).unwrap();
        let first = block.retained();
        let again = block.clone().retained();
        assert_eq!(first.id(), again.id(), "one old id per publication for its lifetime");
        let other = r.publish_ready(1, vec![0.0; 8].into(), PublishHints::default()).unwrap();
        assert_ne!(other.retained().id(), first.id(), "a different publication is a replacement");
        assert_eq!(r.accounting().charged, 64);
        let receipt = block.receipt();
        drop(block);
        let a = r.accounting();
        assert_eq!((a.charged, a.pending_retirement, a.live), (32, 0, 1), "an adapter-owned charge leaves outright");
        assert!(receipt.released());
        assert_eq!(receipt.phase(), ReceiptPhase::Released);
        let mut retired = Vec::new();
        r.drain_retired(&mut retired);
        assert!(retired.is_empty(), "no backing under this contract, nothing to retire");
        drop(first);
        drop(again);
        drop(other);
        assert_eq!(r.accounting().charged, 0);
    }
