use super::*;
use alloc::vec;
use crate::regs::mock::MockUatMemory;
use crate::regs::RTKIT_PRIVATE_VM_BASE;

#[test]
fn ttbat_and_pte_encodings_match_spec() {
    let entry = encode_ttbat_entry(0x10_4000_4000, 0x2a).unwrap();
    assert_eq!(entry, 0x002a_0010_4000_4001);
    assert_eq!(decode_ttbat_entry(entry), Some((0x10_4000_4000, 0x2a)));

    assert_eq!(encode_ttbat_entry(1 << 42, 1), Err(UatError::InvalidPa(1 << 42)));
    let m4_entry = encode_ttbat_entry(0x103_fff0_0000, 1).unwrap();
    assert_eq!(m4_entry, 0x0001_0103_fff0_0001);
    assert_eq!(decode_ttbat_entry(m4_entry), Some((0x103_fff0_0000, 1)));

    assert_eq!(UatProt::try_raw(16), Err(UatError::InvalidProtIndex(16)));
    assert_eq!(UatMemType::try_raw(8), Err(UatError::InvalidAttrIndex(8)));
    assert_eq!(encode_table_desc(0x8_0000_4000).unwrap(), 0x8_0000_4003);
    assert_eq!(encode_legacy_gart_pte_flags(true), 0x00e0_0000_0000_0c03);
    assert_eq!(encode_legacy_gart_pte_flags(false), 0x00a0_0000_0000_0c03);
}

#[test]
fn va_43_bit_boundaries_and_atomic_rollback() {
    let mut mem = MockUatMemory::new(0x10_0000_0000);
    mem.reserve_fixed_region(GPTBAT_PA, UAT_PAGE_SIZE);
    let mut uat = UatTableManager::new_default();

    let ttbr0_last = 0x0000_03ff_ffff_c000u64;
    let ttbr1_last = 0xffff_ffff_ffff_c000u64;
    uat.map_range(&mut mem, 1, ttbr0_last, 0x8_0000_0000, UAT_PAGE_SIZE, UatMapFlags::NORMAL_RW).unwrap();
    uat.map_range(&mut mem, 2, TTBR1_MIN_VA, 0x8_0000_4000, UAT_PAGE_SIZE, UatMapFlags::SHARED_RW).unwrap();
    uat.map_range(&mut mem, 2, ttbr1_last, 0x8_0000_8000, UAT_PAGE_SIZE, UatMapFlags::DEVICE_RW).unwrap();

    assert_eq!(uat.translate(&mem, 1, ttbr0_last + 0x123).unwrap().phys_addr, 0x8_0000_0123);
    assert_eq!(uat.translate(&mem, 2, TTBR1_MIN_VA + 0x45).unwrap().phys_addr, 0x8_0000_4045);
    assert_eq!(uat.translate(&mem, 2, ttbr1_last + 0x3fff).unwrap().phys_addr, 0x8_0000_bfff);

    assert_eq!(
        uat.map_range(&mut mem, 1, 0x0000_0400_0000_0000, 0x8_0001_0000, UAT_PAGE_SIZE, UatMapFlags::NORMAL_RW),
        Err(UatError::InvalidVa(0x0000_0400_0000_0000))
    );
    assert_eq!(uat.clear_context(&mut mem, 0), Err(UatError::ReservedFirmwareSlot));
    assert_eq!(uat.free_all_tables(&mut mem), Err(UatError::ContextStillBound(1)));

    // Fail allocation on the 2nd L3 table across an L2 boundary: atomic rollback leaves zero partial state.
    let l2_cross_va = RTKIT_PRIVATE_VM_BASE + 0x200_0000 - UAT_PAGE_SIZE;
    mem.fail_alloc_after = Some(3);
    assert_eq!(
        uat.map_range(&mut mem, 3, l2_cross_va, 0x9_0000_0000, 2 * UAT_PAGE_SIZE, UatMapFlags::NORMAL_RW),
        Err(UatError::Memory(AgxMemError::OutOfMemory))
    );
    mem.fail_alloc_after = None;
    assert_eq!(uat.owned_table_count(3), 0);
    assert_eq!(uat.translate(&mem, 3, l2_cross_va), Err(UatError::NotMapped(l2_cross_va)));
    assert_eq!(mem.read_u64(GPTBAT_PA + 3 * 16 + 8).unwrap(), 0);

    uat.clear_context(&mut mem, 1).unwrap();
    uat.clear_context(&mut mem, 2).unwrap();
    assert_eq!(mem.live_allocated_pages(), 0);
}

#[test]
fn inherited_l3_unmap_zero_owned_free_guard_and_nonzero_ctx_tlb() {
    let mut mem = MockUatMemory::new(0x10_0000_0000);
    mem.reserve_fixed_region(GPTBAT_PA, UAT_PAGE_SIZE);

    // Pre-populate an inherited L1 -> L2 -> L3 chain in slot 5 (TTBR0).
    let l1_pa = 0x20_0000_0000u64;
    let l2_pa = 0x20_0000_4000u64;
    let l3_pa = 0x20_0000_8000u64;
    for pa in [l1_pa, l2_pa, l3_pa] {
        mem.reserve_fixed_region(pa, UAT_PAGE_SIZE);
    }
    mem.write_u64(GPTBAT_PA + 5 * 16, encode_ttbat_entry(l1_pa, 5).unwrap()).unwrap();
    let va_existing = 0x4000u64;
    let va_temp = 0x8000u64;
    let (l1_idx, l2_idx, l3_idx_existing, _) = va_indices(va_existing);
    let (_, _, l3_idx_temp, _) = va_indices(va_temp);
    mem.write_u64(l1_pa + (l1_idx as u64) * 8, encode_table_desc(l2_pa).unwrap()).unwrap();
    mem.write_u64(l2_pa + (l2_idx as u64) * 8, encode_table_desc(l3_pa).unwrap()).unwrap();
    let pre_pte = encode_l3_pte(0x8_0000_0000, VaSpace::Ttbr0, UatMapFlags::NORMAL_RW).unwrap();
    mem.write_u64(l3_pa + (l3_idx_existing as u64) * 8, pre_pte).unwrap();
    let snap = TtbatSnapshot::capture(&mem, GPTBAT_PA).unwrap();

    let mut uat = UatTableManager::new_default();
    // Modify the inherited L3 table with zero newly allocated tables: map va_temp and unmap va_existing.
    uat.map_range(&mut mem, 5, va_temp, 0x8_0000_4000, UAT_PAGE_SIZE, UatMapFlags::NORMAL_RW).unwrap();
    uat.unmap_range(&mut mem, 5, va_existing, UAT_PAGE_SIZE).unwrap();
    assert_eq!(uat.owned_table_count(5), 0);
    assert_eq!(uat.free_all_tables(&mut mem), Err(UatError::ContextStillBound(5)));

    // Restore must reinstate `pre_pte`, clear `va_temp`, and invalidate nonzero context `5` TLB.
    uat.restore_and_release(&mut mem, &snap).unwrap();
    assert_eq!(mem.read_u64(l3_pa + (l3_idx_existing as u64) * 8).unwrap(), pre_pte);
    assert_eq!(mem.read_u64(l3_pa + (l3_idx_temp as u64) * 8).unwrap(), 0);
    assert!(mem.maintenance.borrow().contains(&("aside1os", 5 << 48)));
    assert_eq!(mem.live_allocated_pages(), 0);
}

#[test]
fn inherited_subtree_l2_crossing_and_snapshot_restore() {
    let mut mem = MockUatMemory::new(0x10_0000_0000);
    mem.reserve_fixed_region(GPTBAT_PA, UAT_PAGE_SIZE);

    let inherited_l1_pa = 0x20_0000_0000u64;
    mem.reserve_fixed_region(inherited_l1_pa, UAT_PAGE_SIZE);
    let slot0_entry = encode_ttbat_entry(inherited_l1_pa, 0).unwrap();
    mem.write_u64(GPTBAT_PA + 8, slot0_entry).unwrap();
    let snap = TtbatSnapshot::capture(&mem, GPTBAT_PA).unwrap();

    let mut uat = UatTableManager::new_default();
    let va_base = RTKIT_PRIVATE_VM_BASE + 0x200_0000 - 2 * UAT_PAGE_SIZE;
    uat.map_range(&mut mem, 0, va_base, 0x9_0000_0000, 4 * UAT_PAGE_SIZE, UatMapFlags::NORMAL_EXEC).unwrap();
    for p in 0..4u64 {
        assert_eq!(
            uat.translate(&mem, 0, va_base + p * UAT_PAGE_SIZE + 0x80).unwrap().phys_addr,
            0x9_0000_0000 + p * UAT_PAGE_SIZE + 0x80
        );
    }

    uat.restore_and_release(&mut mem, &snap).unwrap();
    assert_eq!(mem.read_u64(GPTBAT_PA + 8).unwrap(), slot0_entry);
    let (l1_idx, _, _, _) = va_indices(va_base);
    assert_eq!(mem.read_u64(inherited_l1_pa + (l1_idx as u64) * 8).unwrap(), 0);
    assert!(mem.maintenance.borrow().contains(&("aside1os", 0)));
    assert_eq!(mem.live_allocated_pages(), 0);
}

#[test]
fn g16g_slots_profiles_and_borrowed_root() {
    let mut mem = MockUatMemory::new(0x102_0000_0000);
    let ttbat = 0x103_0000_0000;
    let borrowed = ttbat + 0x4000;
    mem.reserve_fixed_region(ttbat, 0xc000);
    let mut uat = UatTableManager::from_boot_regions(ttbat, borrowed).unwrap();
    let snap = TtbatSnapshot::capture(&mem, ttbat).unwrap();
    initialize_cold_handoff(&mut mem, borrowed + 0x4000).unwrap();
    assert_eq!(mem.maintenance.borrow().len(), 256);
    assert_eq!(mem.read_u64(borrowed + 0x4000).unwrap(), 0x4b1d_0000_0000_0002);
    assert_eq!(mem.read_u32(borrowed + 0x4018).unwrap(), u32::MAX);
    assert_eq!(mem.read_u64(borrowed + 0x4640).unwrap(), 0);
    let va = 0xffff_fc20_0010_0000;
    uat.map_firmware(&mut mem, va, 0x80000, 0x4000, UatMapFlags::FW_SHARED_RO).unwrap();
    assert_eq!(mem.read_u64(ttbat + 8).unwrap(), 0);
    assert_eq!(uat.translate_firmware(&mem, va).unwrap().pte, 0x0080_0000_0008_044b);
    let gpu = 0x70_0000_0000;
    let render = uat.new_address_space(&mut mem, 1).unwrap();
    let compute = uat.new_address_space(&mut mem, 1).unwrap();
    mem.maintenance.borrow_mut().clear();
    uat.bind_space(&mut mem, render).unwrap();
    assert_eq!(&*mem.maintenance.borrow(), &[("dc_cvac", ttbat), ("dsb_oshst", 0), ("aside1os", 1 << 48),
        ("dsb_osh", 0), ("isb", 0), ("dc_cvac", ttbat)]);
    uat.map_range(&mut mem, 1, gpu, 0x90000, 0x4000, UatMapFlags::GPU_SHARED_WO).unwrap();
    uat.retain_slot(1).unwrap();
    assert_eq!(uat.bind_space(&mut mem, compute), Err(UatError::ContextStillBound(1)));
    uat.release_slot(1).unwrap();
    mem.fail_write_after = Some(1);
    assert_eq!(uat.bind_space(&mut mem, compute), Err(UatError::Memory(AgxMemError::Fault)));
    assert_eq!(uat.translate(&mem, 1, gpu).unwrap().phys_addr, 0x90000);
    uat.bind_space(&mut mem, compute).unwrap();
    assert_eq!(uat.translate(&mem, 1, gpu), Err(UatError::NotMapped(gpu)));
    uat.bind_space(&mut mem, render).unwrap();
    assert_eq!(uat.translate(&mem, 1, gpu).unwrap().pte, 0x00a0_0000_0009_0c8b);
    for (flags, mask) in [(UatMapFlags::FW_PRIV_RW,0x00c0_0000_0000_0443),
        (UatMapFlags::FW_SHARED_RW,0x00c0_0000_0000_044b),(UatMapFlags::FW_SHARED_RO,0x0080_0000_0000_044b),
        (UatMapFlags::FW_MMIO_RW,0x00c0_0000_0000_0447),(UatMapFlags::FW_MMIO_RO,0x0080_0000_0000_0447),
        (UatMapFlags::GPU_SHARED_RW,0x00c0_0000_0000_0c8b),(UatMapFlags::GPU_SHARED_RO,0x0080_0000_0000_0c8b),
        (UatMapFlags::GPU_SHARED_WO,0x00a0_0000_0000_0c8b)] {
        assert_eq!(encode_l3_pte(0, VaSpace::Ttbr1, flags), Ok(mask));
    }
    uat.restore_and_release(&mut mem, &snap).unwrap();
    assert_eq!(mem.live_allocated_pages(), 0);
    assert_eq!(mem.read_u64(borrowed + 16).unwrap(), 0);
}

#[test]
fn firmware_leaves_skip_the_walk_and_client_maps_defer_one_tlbi_per_slot() {
    let mut mem = MockUatMemory::new(0x102_0000_0000);
    let ttbat = 0x103_0000_0000;
    mem.reserve_fixed_region(ttbat, 0xc000);
    let mut uat = UatTableManager::from_boot_regions(ttbat, ttbat + 0x4000).unwrap();
    let snap = TtbatSnapshot::capture(&mem, ttbat).unwrap();
    let fw = 0xffff_fc20_0010_0000u64;
    uat.map_firmware(&mut mem, fw, 0x8_0000_0000, 8 * UAT_PAGE_SIZE, UatMapFlags::FW_SHARED_RW).unwrap();

    // Rings, stamps and notifiers resolve without reading table memory.
    mem.take_counters();
    for page in 0..8u64 {
        let at = fw + page * UAT_PAGE_SIZE + 0x40;
        assert_eq!(uat.translate_firmware(&mem, at).unwrap().phys_addr, 0x8_0000_0040 + page * UAT_PAGE_SIZE);
    }
    assert_eq!(mem.take_counters(), (0, 0, vec![]));

    // Unmapping drops the leaf at once; a remap at a new address is what the next lookup sees.
    let third = fw + 3 * UAT_PAGE_SIZE;
    uat.unmap_firmware(&mut mem, third, UAT_PAGE_SIZE).unwrap();
    assert_eq!(uat.translate_firmware(&mem, third), Err(UatError::NotMapped(third)));
    uat.map_firmware(&mut mem, third, 0x9_0000_0000, UAT_PAGE_SIZE, UatMapFlags::FW_SHARED_RW).unwrap();
    assert_eq!(uat.translate_firmware(&mem, third).unwrap().phys_addr, 0x9_0000_0000);

    // A slot's first page installs its root through TTBAT, which invalidates the slot itself;
    // later pages wait for one invalidation per slot ahead of the next submission.
    let gpu = 0x70_0000_0000u64;
    uat.map_range(&mut mem, 1, gpu, 0x8_0010_0000, UAT_PAGE_SIZE, UatMapFlags::GPU_SHARED_RW).unwrap();
    uat.map_range(&mut mem, 2, gpu, 0x8_0020_0000, UAT_PAGE_SIZE, UatMapFlags::GPU_SHARED_RW).unwrap();
    mem.take_counters();
    uat.map_range(&mut mem, 1, gpu + UAT_PAGE_SIZE, 0x8_0010_4000, 7 * UAT_PAGE_SIZE, UatMapFlags::GPU_SHARED_RW).unwrap();
    assert!(mem.take_counters().2.is_empty(), "no TLBI per mapped client page");
    assert_eq!(uat.translate(&mem, 1, gpu + 7 * UAT_PAGE_SIZE).unwrap().phys_addr, 0x8_0011_c000);
    uat.flush_stale(&mem);
    assert_eq!(mem.take_counters(), (0, 4, vec![("aside1os", 1 << 48), ("aside1os", 2 << 48)]));
    uat.flush_stale(&mem);
    assert!(mem.take_counters().2.is_empty());

    // Released tables take their cached leaves with them.
    uat.restore_and_release(&mut mem, &snap).unwrap();
    assert_eq!(uat.translate_firmware(&mem, fw), Err(UatError::NotMapped(fw)));
    assert_eq!(mem.live_allocated_pages(), 0);
}
