#![forbid(unsafe_code)]

use makepad_web_runtime::{
    BrowserContextId as Id, ForkAdmissionError, ForkBackingState, ForkOptions, PhysicalExtentKind::*,
    RetentionController, StorageKey,
};
use std::sync::Arc;

const MIB: u64 = 1 << 20;
const DB: [u8; 16] = [9; 16];

#[test]
fn retention_controller_deduplicates_shared_wal_and_protects_parent_headroom() {
    let mut controller = RetentionController::new(8 * MIB, 5 * MIB, MIB, MIB);
    let wal = RetiredWalSegment { db_uuid: DB, wal_gen: 1 };
    for n in 2..=4 {
        controller.admit_fork(Id(1), Id(n), ForkOptions::default()).unwrap();
        assert!(controller.pin_extent(wal, MIB, Id(n)));
        assert!(!controller.pin_extent(wal, MIB, Id(n)));
    }
    let report = controller.report();
    assert_eq!(report.retired_wal_bytes, MIB);
    assert_eq!(report.total_retained_bytes, MIB);
    assert_eq!(report.holding_forks.len(), 3);
    assert!(report.holding_forks.iter().all(|f| f.reclaimable_bytes == 0));
    for extent in [ReaderPinnedPages { db_uuid: DB, min_tx_id: 1 }, DeletedDbIncarnation { db_uuid: DB },
        OpfsCoWVersion { file_id: 4, version: 5 }] {
        assert!(controller.pin_extent(extent, MIB - 1, Id(2)));
    }
    let report = controller.report();
    assert_eq!(report.profile_retention_budget_bytes, 4 * MIB);
    assert_eq!(report.available_for_new_forks_bytes, 3);
    assert_eq!(report.reserved_parent_headroom_bytes, MIB);
    assert_eq!(controller.admit_fork(Id(1), Id(5), Default::default()),
        Err(ForkAdmissionError::InsufficientRetentionHeadroom { required_bytes: MIB, available_bytes: 3 }));
    assert!(controller.terminate(Id(3)).is_empty());
    assert_eq!(controller.terminate(Id(2)).len(), 3);
    assert_eq!(controller.terminate(Id(4)), [wal]);
    assert_eq!(controller.report().total_retained_bytes, 0);
}

#[test]
fn fork_materialization_preserves_tombstones_and_releases_parent_pins() {
    let mut c = RetentionController::new(1100, 1200, 100, 50);
    let parent = Id(1);
    let child = Id(3);
    let key = StorageKey::IndexedDb(vec![1]);
    let gone = StorageKey::Opfs(vec![2]);
    let untouched = StorageKey::Cookies(vec![3]);
    let value = |b| Some(Arc::<[u8]>::from([b]));
    let seq = c.commit(parent, [(key.clone(), value(1)), (gone.clone(), value(2)), (untouched.clone(), value(3))].into()).unwrap();
    c.admit_fork(parent, Id(2), ForkOptions { ephemeral: false, ..Default::default() }).unwrap();
    let receipt = c.admit_fork(parent, child, Default::default()).unwrap();
    assert_eq!((receipt.boundary_seq, receipt.backing_state), (seq, ForkBackingState::PinnedSnapshot));
    c.commit(parent, [(untouched.clone(), value(4))].into()).unwrap();
    assert_eq!(c.read(child, &untouched), Some([3].as_slice()));
    let wal = RetiredWalSegment { db_uuid: DB, wal_gen: 8 };
    let blob = DeferredBlob { db_uuid: DB, blob_id: 12 };
    assert!(c.pin_extent(wal, 401, child));
    assert!(c.pin_extent(blob, 398, child));
    assert_eq!(c.plan_relief().started_materializations, [child]);
    c.commit(child, [(gone.clone(), None), (key.clone(), value(7))].into()).unwrap();
    assert_eq!(c.read(child, &gone), None);
    assert_eq!(c.read(child, &key), Some([7].as_slice()));
    let before = c.report();
    assert_eq!(c.finish_materialization(child).unwrap(), [wal, blob]);
    let after = c.report();
    assert_eq!(after.holding_forks[1].backing_state, ForkBackingState::Materialized);
    assert_eq!(after.retired_wal_bytes + after.deferred_blob_bytes, 0);
    assert!(after.total_retained_bytes < before.total_retained_bytes);
    assert_eq!(c.read(child, &gone), None);
    assert_eq!(c.read(child, &key), Some([7].as_slice()));
    assert_eq!(c.read(child, &untouched), Some([3].as_slice()));
    assert_eq!(c.read(parent, &gone), Some([2].as_slice()));
    let emergency = Id(4);
    c.admit_fork(parent, emergency, Default::default()).unwrap();
    assert!(c.pin_extent(blob, 900, emergency));
    c.set_free_disk_bytes(100);
    c.report_no_space();
    let actions = c.plan_relief();
    assert!(actions.new_forks_denied);
    assert_eq!(actions.terminated_ephemeral_forks, [emergency]);
    assert_eq!(actions.bytes_reclaimed, 900);
    assert!(c.commit(parent, [(key.clone(), value(9))].into()).is_ok());
    assert_eq!(c.read(parent, &key), Some([9].as_slice()));
}

#[test]
fn materializing_fork_accepts_deletions_while_the_worker_copies() {
    let mut c = RetentionController::new(1000, 1000, 100, 50);
    let key = StorageKey::CacheStorage(vec![1]);
    c.commit(Id(1), [(key.clone(), Some(Arc::from([5u8])))].into()).unwrap();
    c.admit_fork(Id(1), Id(2), Default::default()).unwrap();
    let extent = OpfsCoWVersion { file_id: 1, version: 2 };
    assert!(c.pin_extent(extent, 700, Id(2)));
    assert_eq!(c.plan_relief().started_materializations, [Id(2)]);
    let mut copy = c.materialization(Id(2)).unwrap();
    copy.copy_base();
    c.commit(Id(2), [(key.clone(), None)].into()).unwrap();
    assert_eq!(c.publish(copy).unwrap(), [extent]);
    assert_eq!(c.read(Id(2), &key), None);
    assert_eq!(c.read(Id(1), &key), Some([5].as_slice()));
}
