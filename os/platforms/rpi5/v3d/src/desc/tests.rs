use super::*;
use core::mem::{align_of, size_of};

#[test]
fn record_layouts() {
    assert_eq!(size_of::<GlShaderStateRecord>(), 32);
    assert_eq!(align_of::<GlShaderStateRecord>(), 32);
    assert_eq!(size_of::<GlShaderStateAttributeRecord>(), 16);
    assert_eq!(size_of::<TextureShaderState>(), 24);
    assert_eq!(size_of::<SamplerState>(), 24);
    assert_eq!(align_of::<SamplerState>(), 8);
    assert_eq!(size_of::<TmuConfigParam0>(), 4);
    assert_eq!(size_of::<TmuConfigParam1>(), 4);
    assert_eq!(size_of::<TmuConfigParam2>(), 4);
}

#[test]
fn shader_state_both_steppings() {
    let state = ShaderState {
        flags: ShaderFlags {
            clipping: true,
            cs_instance_id: true,
            cs_base_instance: true,
            vs_vertex_id: true,
            vs_base_instance: true,
            fs_writes_z: true,
            pixel_center_w: true,
            reads_primitive_id: true,
            wait_first_switch: true,
            no_prim_pack: true,
            never_defer_depth: true,
            ..Default::default()
        },
        varyings: 13,
        cs_vpm: Vpm { output_size: 4, min_output: 2, input_size: 3, min_input: 16 },
        vs_vpm: Vpm { output_size: 9, min_output: 5, input_size: 2, min_input: 1 },
        fs: ShaderStage {
            code: 0x1234_5678, uniforms: 0x9000_0004, four_way: true, ..Default::default()
        },
        vs: ShaderStage {
            code: 0x0000_0010, uniforms: 0x5555_5554, final_section: true, ..Default::default()
        },
        cs: ShaderStage {
            code: 0xabcd_ef00, uniforms: 0x1122_3344, propagate_nans: true, ..Default::default()
        },
    };
    let mut expected = [
        0xba, 0x51, 0x1a, 0x0d, 0x24, 0xf3, 0x59, 0x02,
        0x79, 0x56, 0x34, 0x12, 0x04, 0x00, 0x00, 0x90,
        0x12, 0x00, 0x00, 0x00, 0x54, 0x55, 0x55, 0x55,
        0x04, 0xef, 0xcd, 0xab, 0x44, 0x33, 0x22, 0x11,
    ];
    assert_eq!(state.encode(V3dStepping::C0C1).unwrap().0, expected);
    expected[..3].copy_from_slice(&[0x9a, 0x92, 0xd2]);
    assert_eq!(state.encode(V3dStepping::D0).unwrap().0, expected);
}

#[test]
fn draw_index_requires_d0() {
    let base = ShaderFlags::default();
    for (flags, bits) in [
        (ShaderFlags { cs_base_vertex: true, ..base }, 0x020),
        (ShaderFlags { cs_draw_index: true, ..base }, 0x040),
        (ShaderFlags { vs_base_vertex: true, ..base }, 0x400),
        (ShaderFlags { vs_draw_index: true, ..base }, 0x800),
    ] {
        assert_eq!(flags.encode(V3dStepping::C0C1), Err(Error::InvalidField));
        assert_eq!(flags.encode(V3dStepping::D0), Ok(bits));
    }
}

#[test]
fn attribute_format_divisor_and_clamp() {
    let attr = Attribute {
        address: 0x1122_3344,
        components: 4,
        ty: AttributeType::Short,
        signed: true,
        normalized: true,
        as_int: false,
        cs_values: 2,
        vs_values: 4,
        divisor: 0x1234,
        stride: 24,
        max_index: 0xabcd_ef01,
    };
    assert_eq!(attr.encode().unwrap().0, [
        0x44, 0x33, 0x22, 0x11, 0x74, 0x42, 0x34, 0x12,
        0x18, 0x00, 0x00, 0x00, 0x01, 0xef, 0xcd, 0xab,
    ]);
    assert_eq!(Attribute { components: 3, as_int: true, ..attr }.encode().unwrap().0[4], 0xf7);
    assert_eq!(Attribute { components: 0, ..attr }.encode(), Err(Error::InvalidField));
    assert_eq!(Attribute { cs_values: 16, ..attr }.encode(), Err(Error::InvalidField));
}

#[test]
fn rejects_overlapping_code_flags_and_bad_vpm_counts() {
    let mut state = ShaderState::default();
    state.cs.code = 4;
    assert_eq!(state.encode(V3dStepping::D0), Err(Error::InvalidField));
    state.cs.code = 8;
    for count in [0, 17] {
        state.vs_vpm.min_input = count;
        assert_eq!(state.encode(V3dStepping::D0), Err(Error::InvalidField));
    }
    state.vs_vpm.min_input = 2;
    state.cs_vpm.output_size = 16;
    assert_eq!(state.encode(V3dStepping::C0C1), Err(Error::InvalidField));
}

#[test]
fn texture_swap_moves_out_of_swizzle_at_iprev_five() {
    let tex = Texture {
        address: 0x89ab_cdc0,
        flip_x: true,
        transfer: TransferFunc::PqBt1886,
        reverse: true,
        rb_swap: true,
        array_stride: 0x12_3456 * 64,
        width: 0x2345,
        height: 0x3210,
        depth: 0x2315,
        format: TextureDataFormat::Rgba32ui,
        max_level: 11,
        base_level: 4,
        ub_pad: 13,
        xor: true,
        xor_disable: false,
        chroma_offset_y: true,
        cb_address: 0xfedc_ba80,
        cr_address: 0x1234_5640,
        ..Default::default()
    };
    assert_eq!(tex.encode(2).unwrap().0, [
        0xf1, 0xcd, 0xab, 0x89, 0x56, 0x34, 0x12, 0x14,
        0x8d, 0x10, 0x72, 0xc5, 0x18, 0xcf, 0xa9, 0x4b,
        0x5d, 0xaa, 0xcb, 0xed, 0x9f, 0x15, 0x8d, 0x04,
    ]);
    for revision in [5, 7, 10] {
        assert_eq!(tex.encode(revision).unwrap().0, [
            0xf1, 0xcd, 0xab, 0x89, 0xad, 0x68, 0x24, 0x14,
            0x8d, 0x10, 0x72, 0xc5, 0x18, 0xaf, 0xb1, 0x4b,
            0x5d, 0xaa, 0xcb, 0xed, 0x9f, 0x15, 0x8d, 0x04,
        ]);
    }
}

#[test]
fn texture_dimensions_and_stride_limits() {
    let tex = Texture {
        address: 0x4000, width: 16384, height: 16384, ..Default::default()
    };
    assert_eq!(tex.encode(10).unwrap().0, [
        0x00, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x40, 0x00, 0x40, 0xa8, 0xb1, 0x00,
        0xc0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ]);
    let large = Texture { array_stride: 0xffff_ffc0, ..tex };
    assert_eq!(&large.encode(2).unwrap().0[4..8], &[0xff, 0xff, 0xff, 0x03]);
    assert_eq!(large.encode(5), Err(Error::InvalidField));
    for invalid in [
        Texture { address: 0x4020, ..tex },
        Texture { cb_address: 4, ..tex },
        Texture { cr_address: 1, ..tex },
        Texture { array_stride: 63, ..tex },
        Texture { ub_pad: 16, ..tex },
        Texture { width: 16385, ..tex },
        Texture { height: 0, ..tex },
        Texture { depth: 0, ..tex },
        Texture { base_level: 1, ..tex },
        Texture { max_level: 16, ..tex },
        Texture { xor: true, ..tex },
    ] {
        assert_eq!(invalid.encode(10), Err(Error::InvalidField));
    }
}

#[test]
fn sampler_fixed_point_and_border_words() {
    let sampler = Sampler {
        mag: FilterMode::Nearest,
        min: FilterMode::Linear,
        mip: FilterMode::Nearest,
        anisotropy: true,
        compare: CompareFunc::GreaterEqual,
        srgb_disable: true,
        min_lod: 0x293,
        max_lod: 0xbc4,
        bias: -200,
        wrap_s: WrapMode::Mirror,
        wrap_t: WrapMode::Border,
        wrap_r: WrapMode::MirrorOnce,
        wrap_i_border: true,
        border_mode: BorderColorMode::Follows,
        max_anisotropy: 2,
        border: [0x1234_5678, 0xdead_beef, 0x0123_4567, 0x9876_5432],
    };
    assert_eq!(sampler.encode().unwrap().0, [
        0xed, 0x93, 0x42, 0xbc, 0x38, 0xff, 0x1a, 0x5f,
        0x78, 0x56, 0x34, 0x12, 0xef, 0xbe, 0xad, 0xde,
        0x67, 0x45, 0x23, 0x01, 0x32, 0x54, 0x76, 0x98,
    ]);
    assert_eq!(Sampler { max_lod: 0x1000, ..sampler }.encode(), Err(Error::InvalidField));
    assert_eq!(Sampler { min_lod: 0xbc5, ..sampler }.encode(), Err(Error::InvalidField));
    assert_eq!(Sampler { max_anisotropy: 4, ..sampler }.encode(), Err(Error::InvalidField));
}

#[test]
fn tmu_addresses_and_signed_offsets() {
    assert_eq!(TmuConfigParam0::new(0xabcd_1230, 4).unwrap().0, 0xabcd_1234);
    assert_eq!(TmuConfigParam0::new(0x4018, 0), Err(Error::InvalidField));
    assert_eq!(TmuConfigParam0::new(0x4010, 5), Err(Error::InvalidField));
    assert_eq!(TmuConfigParam1::new(0xfedc_1238, true, false, true).unwrap().0, 0xfedc_123d);
    assert_eq!(TmuConfigParam1::new(0x1014, false, false, false), Err(Error::InvalidField));
    let config = TmuConfig {
        offset_format_8: true,
        sample_number: 2,
        coefficient_mode: true,
        gather_component: 3,
        gather_mode: true,
        offsets: [-8, 7, -1],
        op: TmuOp::XorNot,
        lod_query: true,
        write_conversion: true,
        ..Default::default()
    };
    assert_eq!(config.encode().unwrap().0, 0x05af_78f9);
    assert_eq!(TmuConfig::default().encode().unwrap().0, 0x00f0_0000);
    assert_eq!(TmuConfigParam2::default().0, 0x00f0_0000);
    for offset in [-9, 8] {
        let invalid = TmuConfig { offsets: [0, offset, 0], ..config };
        assert_eq!(invalid.encode(), Err(Error::InvalidField));
    }
}
