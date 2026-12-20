use apple_ave::{ave_hevc_level, AveHevcParamSets, AveSessionConfig, AveStartHevcLayout};
use apple_avd::h264::RawNalBitReader;

/// Checks the resident 16:10 mode before the on-device HEVC benchmark.
#[cfg_attr(test, test)]
pub fn desklink_hevc_3840x2400() -> Result<(), &'static str> {
    let (width, height, fps) = (3840, 2400, 120);
    let cfg = AveSessionConfig::desklink_hevc(width, height, fps, 35_000);
    cfg.validate().map_err(|_| "invalid 16:10 HEVC mode")?;
    let layout = AveStartHevcLayout::for_resolution(width, height);
    let base = 0x4000;
    let (buffers, used) = layout.carve_from_pool(base, [0; 3], [0; 3]);
    if (layout.ctu32_w, layout.ctu32_h) != (120, 75)
        || layout.ec_data_bytes != 0x900 * 120 * 38
        || layout.coded_data_slot_bytes < width * height * 3 / 2
        || buffers.out_ring_iovas[3] + u64::from(layout.ec_slot_alloc) != base + used as u64
        || used != layout.internal_pool_bytes()
    {
        return Err("invalid 16:10 HEVC buffer geometry");
    }

    let sets = AveHevcParamSets::build(width, height, fps, true);
    let mut annex_b = [0; 256];
    if sets.write_combined(&mut annex_b) == 0 { return Err("HEVC parameter sets exceed handoff buffer"); }
    for (offset, nal_type) in [(0, 32), (sets.vps_len, 33), (sets.vps_len + sets.sps_len, 34)] {
        if annex_b.get(offset..offset + 6) != Some(&[0, 0, 0, 1, nal_type << 1, 1]) {
            return Err("invalid HEVC parameter set NAL");
        }
    }
    // The reader skips one NAL header byte. Start at the second HEVC header byte.
    let invalid = |_| "truncated HEVC SPS";
    let mut sps = RawNalBitReader::new(&sets.sps[5..sets.sps_len]).map_err(invalid)?;
    for _ in 0..3 { sps.read_bits(32).map_err(invalid)?; } // SPS header and profile/tier
    if ave_hevc_level(width, height, fps) != (12, 183)
        || sps.read_bits(8).map_err(invalid)? != 183
        || sps.read_ue().map_err(invalid)? != 0
        || sps.read_ue().map_err(invalid)? != 1
        || sps.read_ue().map_err(invalid)? != width
        || sps.read_ue().map_err(invalid)? != height
        || sps.read_flag().map_err(invalid)?
    {
        return Err("HEVC SPS does not signal uncropped 3840x2400 4:2:0 at level 6.1");
    }
    Ok(())
}
