use super::*;

#[test]
fn o3_recursive_frame_cap_retries_inlined_overflow_and_caches_own_huge_frame() {
    isolated_test!(o3_recursive_frame_cap_retries_inlined_overflow_and_caches_own_huge_frame);
    use crate::cache::{tests::open_test_cache, warm_count as wc, CacheCell};
    crate::borrowck::lazy::disable_gandalf();
    let (mut u, ids) = crate::jit::tests::unit_of("recursive_frames", "#![no_std]
        #[inline(always)] pub fn helper(n: u32) -> u64 {
            let mut buf = [0u64; 2200];
            buf[(n as usize) & 2047] = n as u64;
            buf[((n >> 1) as usize) & 2047]
        }
        pub fn rec_inlined(n: u32) -> u64 {
            if n == 0 { return 1; }
            helper(n) ^ rec_inlined(n - 1)
        }
        pub fn rec_own_huge(n: u32) -> u64 {
            if n == 0 { return 1; }
            let mut buf = [0u64; 2200];
            buf[(n as usize) & 2047] = n as u64;
            rec_own_huge(n - 1) ^ buf[((n >> 1) as usize) & 2047]
        }", &["helper", "rec_inlined", "rec_own_huge"], false);
    let [helper, rec_inlined, rec_own_huge] = ids[..] else { unreachable!() };
    let up: *mut Unit = &mut *u;
    let root = std::env::temp_dir().join(format!("relax-recursive-frames-{}", std::process::id()));
    queue::stop_workers(std::time::Duration::from_secs(1));
    owner::call(owner::Class::Program, || unsafe {
        // Keep the helper call in the starting RIR. O3 gets its own normal inline policy.
        let opt = u.opt;
        u.opt.inline = false;
        u.opt.inline_all = false;
        for id in [helper, rec_inlined, rec_own_huge] {
            let (code, pc, relocs) = compile_fn(up, id).unwrap();
            u.install(id, &code, &relocs, pc, 0).unwrap();
        }
        u.opt = opt;
        u.cache = Some(Box::new(CacheCell::new(open_test_cache(&u, &root))));
    });
    let frame = wc::get(wc::O3_FRAME);
    let written = wc::get(wc::O3_WRITTEN);
    assert!(unsafe { compile_tier1(up, rec_inlined) });
    owner::call(owner::Class::Program, || {
        u.flush_cache_records();
        u.cache.as_mut().unwrap().flush().unwrap();
    });
    assert!(u.fns[rec_inlined as usize].is_o3(Ordering::Acquire));
    assert_eq!(wc::get(wc::O3_FRAME), frame);
    assert_eq!(wc::get(wc::O3_WRITTEN), written + 1);
    assert_eq!(open_test_cache(&u, &root).slot_entry_rank(&u, rec_inlined), Some(Some(7)));
    assert!(unsafe { compile_tier1(up, rec_own_huge) });
    owner::call(owner::Class::Program, || {
        u.flush_cache_records();
        u.cache.as_mut().unwrap().flush().unwrap();
    });
    assert!(u.fns[rec_own_huge as usize].is_o3(Ordering::Acquire));
    assert_eq!(wc::get(wc::O3_FRAME), frame);
    assert_eq!(wc::get(wc::O3_WRITTEN), written + 2);
    let mut cache = open_test_cache(&u, &root);
    assert_eq!(cache.slot_entry_rank(&u, rec_own_huge), Some(Some(7)));
    drop(u);
    std::fs::remove_dir_all(root).unwrap();
}
