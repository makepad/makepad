use super::*;

#[test]
fn synchronization_and_thread_control() {
    let mut list = CommandList::new();
    list.halt();
    list.nop();
    list.flush();
    list.flush_all_state();
    list.start_tile_binning();
    list.increment_semaphore();
    list.wait_on_semaphore();
    list.wait_for_previous_frame();
    list.enable_z_only_rendering();
    list.disable_z_only_rendering();
    list.end_of_z_only_rendering_in_frame();
    list.end_of_rendering();
    list.wait_for_transform_feedback(0xa3);
    assert_eq!(list.as_bytes(), &[0, 1, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 0xa3]);
}

#[test]
fn branches_preserve_byte_addresses() {
    let mut list = CommandList::new();
    list.branch_to_auto_chained_sub_list(0x0403_0201);
    list.branch(0x0807_0605);
    list.branch_to_sub_list(0x0c0b_0a09);
    list.return_from_sub_list();
    list.flush_vcd_cache();
    list.start_address_of_generic_tile_list(0x0403_0201, 0x0807_0605);
    list.branch_to_implicit_tile_list(7);
    list.branch_to_explicit_supertile(1, 2, 3, 0x0706_0504);
    assert_eq!(list.as_bytes(), &[
        15, 1, 2, 3, 4,
        16, 5, 6, 7, 8,
        17, 9, 10, 11, 12,
        18, 19,
        20, 1, 2, 3, 4, 5, 6, 7, 8,
        21, 7,
        22, 1, 2, 3, 4, 5, 6, 7,
    ]);
}

#[test]
fn tile_markers_and_coordinates() {
    let mut list = CommandList::new();
    list.supertile_coordinates(0x40, 0x80);
    list.tile_coordinates(0xabc, 0xdef).unwrap();
    list.clear_render_targets();
    list.end_of_loads();
    list.end_of_tile_marker();
    list.tile_coordinates_implicit();
    list.tile_list_initial_block_size(BlockSize::B128, true);
    assert_eq!(list.as_bytes(), &[
        23, 0x40, 0x80, 124, 0xbc, 0xfa, 0xde, 25, 26, 27, 125, 126, 5,
    ]);
}

#[test]
fn frame_extent_bias_applies_only_to_binning() {
    let mut list = CommandList::new();
    list.number_of_layers(1).unwrap();
    list.number_of_layers(256).unwrap();
    list.tile_binning_mode_cfg(1920, 1080, [64, 64], BlockSize::B128, BlockSize::B64).unwrap();
    list.tile_rendering_mode_cfg_common(1920, 1080, [64, 64], RenderConfig::default()).unwrap();
    assert_eq!(list.as_bytes(), &[
        119, 0, 119, 255,
        120, 4, 0x1b, 0, 0, 0x7f, 7, 0x37, 4,
        121, 0, 0x80, 7, 0x38, 4, 0x10, 0xb0, 1,
    ]);
}

#[test]
fn asymmetric_tiles_and_depth() {
    let mut list = CommandList::new();
    list.tile_binning_mode_cfg(2, 1, [32, 16], BlockSize::B64, BlockSize::B256).unwrap();
    list.tile_rendering_mode_cfg_common(2, 1, [32, 16], RenderConfig {
        targets: 8,
        multisample: true,
        double_buffer: false,
        depth: Some(InternalDepthType::Depth24),
        early_z_greater: true,
        early_z_disable: true,
        early_clear: true,
    }).unwrap();
    list.zs_clear_values(0.75, 0xfa);
    assert_eq!(list.as_bytes(), &[
        120, 0x20, 10, 0, 0, 1, 0, 0, 0,
        121, 0x70, 2, 0, 1, 0, 0xe4, 0xa8, 0,
        121, 1, 0xfa, 0, 0, 0x40, 0x3f, 0, 0,
    ]);
}

#[test]
fn clear_color_splits_at_32_and_72_bits() {
    let mut list = CommandList::new();
    let clear = [0x0403_0201, 0x0807_0605, 0x0c0b_0a09, 0x100f_0e0d];
    list.render_target(0, 0, 1, InternalBpp::Bpp32, RenderTargetTypeClamp::Unorm8, clear).unwrap();
    list.render_target(7, 0x123, 98, InternalBpp::Bpp128, RenderTargetTypeClamp::Float32, clear).unwrap();
    assert_eq!(list.as_bytes(), &[
        121, 2, 0, 0, 0x40, 1, 2, 3, 4,
        121, 0xba, 0x91, 0x84, 0x55, 1, 2, 3, 4,
        121, 0x3b, 0, 0, 5, 6, 7, 8, 9,
        121, 0x3c, 10, 11, 12, 13, 14, 15, 16,
    ]);
}

#[test]
fn supertile_roundup_and_aligned_base() {
    let mut list = CommandList::new();
    list.supertile_cfg([0x345, 0x678], [8, 16], true, true, 5).unwrap();
    list.tile_list_set_base(7, 0x1234_56c0).unwrap();
    assert_eq!(list.as_bytes(), &[
        122, 7, 15, 105, 104, 0x45, 0x83, 0x67, 0x91,
        123, 0xc7, 0x56, 0x34, 0x12,
    ]);
}

#[test]
fn bgra_scanout_and_uif_depth_stencil_transfers() {
    let mut list = CommandList::new();
    list.store_tile_buffer_general(TileBuffer {
        stride: 7680,
        height: 1080,
        swap_rb: true,
        address: 0x0403_0200,
        ..TileBuffer::default()
    }, 0, false).unwrap();
    let zs = TileBuffer {
        buffer: BufferToStore::ZStencil,
        memory: MemoryFormat::UifXor,
        format: OutputImageFormat::D24s8,
        address: 0x1234_5600,
        height: 0x1234,
        stride: 0xabcde,
        flip_y: true,
        decimate: 3,
        reverse: true,
        swap_rb: false,
    };
    list.store_tile_buffer_general(zs, 2, true).unwrap();
    list.load_tile_buffer_general(zs, true).unwrap();
    list.load_tile_buffer_general(TileBuffer {
        buffer: BufferToStore::Z,
        memory: MemoryFormat::UifNoXor,
        format: OutputImageFormat::D32f,
        decimate: 1,
        stride: 32,
        height: 256,
        flip_y: false,
        reverse: false,
        ..zs
    }, false).unwrap();
    assert_eq!(list.as_bytes(), &[
        29, 0, 0xb0, 0x11, 0, 0xe0, 1, 0x38, 4, 0, 2, 3, 4,
        29, 0xdb, 0xbe, 0x0e, 0xe0, 0xcd, 0xab, 0x34, 0x12, 0, 0x56, 0x34, 0x12,
        30, 0xdb, 0xbc, 0x0e, 0xe0, 0xcd, 0xab, 0x34, 0x12, 0, 0x56, 0x34, 0x12,
        30, 0x49, 0x84, 2, 0, 2, 0, 0, 1, 0, 0x56, 0x34, 0x12,
    ]);
}

#[test]
fn indexed_draw_formats_and_restart() {
    let mut list = CommandList::new();
    list.base_vertex_base_instance(1, 2);
    list.index_buffer_setup(0x1234_5600, 0x10000);
    list.indexed_prim_list(PrimitiveMode::Triangles, IndexType::U16, 7, true, 0x109).unwrap();
    list.indirect_indexed_instanced_prim_list(
        PrimitiveMode::TriangleFan, IndexType::U8, 2, true, 0x0807_0600, 5,
    ).unwrap();
    list.indexed_instanced_prim_list(
        PrimitiveMode::TriangleStrip, IndexType::U32, 0x0102_0304, false, 5, 6,
    ).unwrap();
    assert_eq!(list.as_bytes(), &[
        43, 1, 0, 0, 0, 2, 0, 0, 0,
        44, 0, 0x56, 0x34, 0x12, 0, 0, 1, 0,
        32, 0x44, 7, 0, 0, 0x80, 9, 1, 0, 0,
        33, 6, 2, 0, 0, 0x80, 0, 6, 7, 8, 5,
        34, 0x85, 4, 3, 2, 1, 5, 0, 0, 0, 6, 0, 0, 0,
    ]);
}

#[test]
fn vertex_array_draws_keep_all_length_bits() {
    let mut list = CommandList::new();
    list.vertex_array_prims(PrimitiveMode::Triangles, 0x8000_0003, 4);
    list.indirect_vertex_array_instanced_prims(PrimitiveMode::Lines, 5, 0x0403_0200, 4);
    list.vertex_array_instanced_prims(PrimitiveMode::TriangleStrip, 8, 10, 4);
    list.vertex_array_single_instance_prims(PrimitiveMode::PointsTf, 10, 100, 8);
    assert_eq!(list.as_bytes(), &[
        36, 4, 3, 0, 0, 0x80, 4, 0, 0, 0,
        37, 1, 5, 0, 0, 0, 0, 2, 3, 4, 4,
        38, 5, 8, 0, 0, 0, 10, 0, 0, 0, 4, 0, 0, 0,
        39, 16, 10, 0, 0, 0, 100, 0, 0, 0, 8, 0, 0, 0,
    ]);
}

#[test]
fn primitive_ids_and_formats() {
    let mut list = CommandList::new();
    list.set_instance_id(0x0403_0201);
    list.set_primitive_id(0x0807_0605);
    list.prim_list_format(PrimitiveMode::Points);
    list.prim_list_format(PrimitiveMode::LineLoop);
    list.prim_list_format(PrimitiveMode::Triangles);
    list.prim_list_format(PrimitiveMode::TriangleFanTf);
    list.serial_number_list_start(0x1234_5680, BlockSize::B256).unwrap();
    assert_eq!(list.as_bytes(), &[
        54, 1, 2, 3, 4, 55, 5, 6, 7, 8,
        56, 0, 56, 1, 56, 2, 56, 0x82,
        57, 0x82, 0x56, 0x34, 0x12,
    ]);
}

#[test]
fn shader_and_vcm_bindings() {
    let mut list = CommandList::new();
    list.gl_shader_state(0x1234_56a0, 31).unwrap();
    list.gl_shader_state_extended(0x1234_56a0, 1, true, false).unwrap();
    list.gl_shader_state_extended(0x1234_56a0, 2, false, true).unwrap();
    list.gl_shader_state_extended(0x1234_56a0, 3, true, true).unwrap();
    list.vcm_cache_size(10, 5).unwrap();
    assert_eq!(list.as_bytes(), &[
        64, 0xbf, 0x56, 0x34, 0x12,
        65, 0xa1, 0x56, 0x34, 0x12,
        66, 0xa2, 0x56, 0x34, 0x12,
        67, 0xa3, 0x56, 0x34, 0x12,
        71, 0x5a,
    ]);
}

#[test]
fn stencil_and_eight_target_blend_state() {
    let mut list = CommandList::new();
    list.stencil_cfg(Stencil {
        reference: 0x10, test_mask: 0xf0, test: CompareFunc::NotEqual,
        stencil_fail: StencilOp::Incr, depth_fail: StencilOp::Invert,
        pass: StencilOp::Replace, front: true, back: true, write_mask: 0x0f,
    });
    list.blend_enables(0x81);
    list.blend_cfg(0x81,
        Blend { mode: BlendMode::Sub, src: BlendFactor::One, dst: BlendFactor::Zero },
        Blend { mode: BlendMode::Lighten, src: BlendFactor::SrcAlpha, dst: BlendFactor::InvSrcAlpha },
    );
    list.blend_constant_color([0x3c00, 0x3800, 0xbc00, 0]);
    list.color_write_masks(0xabcd_1234);
    assert_eq!(list.as_bytes(), &[
        80, 0x10, 0xf0, 0x5d, 0x35, 0x0f,
        83, 0x81,
        84, 0x11, 0x80, 0x76, 0x81,
        86, 0, 0x3c, 0, 0x38, 0, 0xbc, 0, 0,
        87, 0x34, 0x12, 0xcd, 0xab,
    ]);
}

#[test]
fn varying_groups() {
    let mut list = CommandList::new();
    let flags = VaryingFlags {
        group: 12, lower: VaryingFlagsAction::Zeroed, higher: VaryingFlagsAction::Set, mask: 0xabcdef,
    };
    list.zero_all_centroid_flags();
    list.centroid_flags(flags).unwrap();
    list.zero_all_flat_shade_flags();
    list.flat_shade_flags(flags).unwrap();
    list.zero_all_non_perspective_flags();
    list.non_perspective_flags(flags).unwrap();
    assert_eq!(list.as_bytes(), &[
        88, 89, 0x9c, 0xef, 0xcd, 0xab,
        97, 98, 0x9c, 0xef, 0xcd, 0xab,
        99, 100, 0x9c, 0xef, 0xcd, 0xab,
    ]);
}

#[test]
fn sample_query_and_raster_state() {
    let mut list = CommandList::new();
    list.sample_state(9, f32::from_bits(0x3e81_ffff)).unwrap();
    list.occlusion_query_counter(0x0403_0200);
    list.depth_bounds_test_limits(0.25, 1.0);
    list.cfg_bits(CfgBits {
        forward: true, reverse: false, clockwise: true, depth_offset: true,
        line_rasterization: true, depth_bounds: true, oversample: 2, z_clamp: true,
        wireframe: true, depth_test: CompareFunc::LessEqual, depth_write: true,
        stencil: true, blend: true, point_fill: true, provoking_vertex: true,
        z_clip: ZClipMode::ZeroToOne,
    }).unwrap();
    assert_eq!(list.as_bytes(), &[
        91, 9, 0, 0x81, 0x3e,
        92, 0, 2, 3, 4,
        93, 0, 0, 0x80, 0x3e, 0, 0, 0x80, 0x3f,
        96, 0xbd, 0xbc, 0xbc,
    ]);
}

#[test]
fn raster_sizes_and_f187_depth_offset() {
    let mut list = CommandList::new();
    list.point_size(2.0);
    list.line_width(0.5);
    list.depth_offset(f32::from_bits(0x3f12_ffff), f32::from_bits(0xbf34_cdef), -1.0);
    assert_eq!(list.as_bytes(), &[
        104, 0, 0, 0, 0x40,
        105, 0, 0, 0, 0x3f,
        106, 0x12, 0x3f, 0x34, 0xbf, 0, 0, 0x80, 0xbf,
    ]);
}

#[test]
fn viewport_and_clipper_use_64_units_per_pixel() {
    let mut list = CommandList::new();
    list.clip_window(12, 24, 1920, 1080);
    list.viewport_offset(1.5, 2.25, -1, 3).unwrap();
    list.clipper_z_min_max_clipping_planes(-1.0, 1.0);
    list.clipper_xy_scaling(2.0, -0.5);
    list.clipper_z_scale_and_offset(1.0, 0.0);
    list.clipper_z_scale_and_offset_no_guardband(0.5, 0.25);
    assert_eq!(list.as_bytes(), &[
        107, 12, 0, 24, 0, 0x80, 7, 0x38, 4,
        108, 0x80, 1, 0xc0, 0xff, 0x40, 2, 0xc0, 0,
        109, 0, 0, 0x80, 0xbf, 0, 0, 0x80, 0x3f,
        110, 0, 0, 0, 0x43, 0, 0, 0, 0xc2,
        111, 0, 0, 0x80, 0x3f, 0, 0, 0, 0,
        112, 0, 0, 0, 0x3f, 0, 0, 0x80, 0x3e,
    ]);
}

#[test]
fn invalid_fields_leave_list_unchanged() {
    let mut list = CommandList::new();
    list.nop();
    assert!(list.gl_shader_state(0x1001, 1).is_err());
    assert!(list.gl_shader_state(0x1000, 32).is_err());
    assert!(list.tile_list_set_base(0, 0x1020).is_err());
    assert!(list.tile_coordinates(0, 4096).is_err());
    assert!(list.supertile_cfg([256, 1], [1, 1], false, false, 1).is_err());
    assert!(list.supertile_cfg([1, 1], [0, 1], false, false, 1).is_err());
    assert!(list.number_of_layers(0).is_err());
    assert!(list.tile_binning_mode_cfg(0, 1, [64, 64], BlockSize::B128, BlockSize::B64).is_err());
    assert!(list.tile_binning_mode_cfg(1, 1, [8, 12], BlockSize::B128, BlockSize::B64).is_err());
    assert!(list.render_target(8, 0, 1, InternalBpp::Bpp32, RenderTargetTypeClamp::Unorm8, [0; 4]).is_err());
    assert!(list.render_target(0, 0, 0, InternalBpp::Bpp32, RenderTargetTypeClamp::Unorm8, [0; 4]).is_err());
    assert!(list.load_tile_buffer_general(TileBuffer { stride: 1 << 20, ..TileBuffer::default() }, false).is_err());
    assert!(list.indexed_prim_list(PrimitiveMode::Triangles, IndexType::U32, 1 << 31, false, 0).is_err());
    assert!(list.viewport_offset(0.0, f32::NAN, 0, 0).is_err());
    assert!(list.viewport_offset(0.0, 0.0, -513, 0).is_err());
    assert!(list.viewport_offset(16384.0, 0.0, 0, 0).is_err());
    assert_eq!(list.into_bytes(), [1]);
}
