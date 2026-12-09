#![forbid(unsafe_code)]

//! Matroska / WebM `SimpleBlock`, `BlockGroup`, and lacing parser (RFC 9559 §10).

use crate::ebml::{parse_children, read_sint, read_uint, read_vint_signed, read_vint_unsigned};
use crate::{
    WebmError, WebmEvent, WebmPacket, WebmTrack, ID_BLOCK, ID_BLOCK_DURATION, ID_DISCARD_PADDING,
    ID_REFERENCE_BLOCK, MAX_WEBM_LACE_FRAMES,
};

pub(crate) fn scale_ticks_ns(ticks: i128, scale_ns: u64) -> Result<i64, WebmError> {
    let scaled = ticks
        .checked_mul(i128::from(scale_ns))
        .ok_or(WebmError::Malformed("timestamp overflow"))?;
    i64::try_from(scaled).map_err(|_| WebmError::Malformed("timestamp out of i64 range"))
}

pub(crate) fn parse_block_group(
    payload: &[u8],
    timestamp_scale_ns: u64,
    cluster_timestamp: Option<u64>,
    tracks: &[WebmTrack],
    events: &mut Vec<WebmEvent>,
) -> Result<(), WebmError> {
    let mut block_data: Option<&[u8]> = None;
    let mut block_duration_ticks: Option<u64> = None;
    let mut has_reference = false;
    let mut discard_padding_ns = 0i64;

    for (cid, body) in parse_children(payload)? {
        match cid {
            ID_BLOCK => block_data = Some(body),
            ID_BLOCK_DURATION => block_duration_ticks = Some(read_uint(body)?),
            ID_REFERENCE_BLOCK => {
                let _ = read_sint(body)?;
                has_reference = true;
            }
            ID_DISCARD_PADDING => discard_padding_ns = read_sint(body)?,
            _ => {}
        }
    }
    let Some(block) = block_data else {
        return Err(WebmError::Malformed("BlockGroup missing Block"));
    };
    let duration_ns = match block_duration_ticks {
        Some(ticks) => Some(scale_ticks_ns(i128::from(ticks), timestamp_scale_ns)?),
        None => None,
    };
    parse_block(
        block,
        false,
        Some(!has_reference),
        duration_ns,
        discard_padding_ns,
        timestamp_scale_ns,
        cluster_timestamp,
        tracks,
        events,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn parse_block(
    data: &[u8],
    is_simple_block: bool,
    block_group_keyframe: Option<bool>,
    group_duration_ns: Option<i64>,
    discard_padding_ns: i64,
    timestamp_scale_ns: u64,
    cluster_timestamp: Option<u64>,
    tracks: &[WebmTrack],
    events: &mut Vec<WebmEvent>,
) -> Result<(), WebmError> {
    let cluster_ts = cluster_timestamp
        .ok_or(WebmError::Malformed("block before cluster Timestamp"))?;
    let (track_number, tn_len) =
        read_vint_unsigned(data)?.ok_or(WebmError::Malformed("truncated block TrackNumber"))?;
    if data.len() < tn_len + 3 {
        return Err(WebmError::Malformed("truncated block header"));
    }
    let rel_ts = i16::from_be_bytes([data[tn_len], data[tn_len + 1]]);
    let flags = data[tn_len + 2];
    let payload = &data[tn_len + 3..];

    let is_keyframe = if is_simple_block {
        (flags & 0x80) != 0
    } else {
        block_group_keyframe.unwrap_or(false)
    };
    let lacing = (flags >> 1) & 0x03;
    let frames = split_laced_frames(payload, lacing)?;

    let base_ticks = i128::from(cluster_ts) + i128::from(rel_ts);
    let base_pts_ns = scale_ticks_ns(base_ticks, timestamp_scale_ns)?;

    let default_dur = tracks
        .iter()
        .find(|t| t.track_number == track_number)
        .map_or(0i64, |t| t.default_duration_ns.min(i64::MAX as u64) as i64);
    let frame_count = frames.len() as i64;
    let per_frame_dur = match group_duration_ns {
        Some(total) if frame_count > 0 => total / frame_count,
        _ => default_dur,
    };

    for (idx, frame_slice) in frames.into_iter().enumerate() {
        let offset_ns = (idx as i64)
            .checked_mul(per_frame_dur)
            .ok_or(WebmError::Malformed("laced timestamp overflow"))?;
        let pts_ns = base_pts_ns
            .checked_add(offset_ns)
            .ok_or(WebmError::Malformed("PTS overflow"))?;
        let frame_discard = if idx + 1 == frame_count as usize {
            discard_padding_ns
        } else {
            0
        };
        events.push(WebmEvent::Packet(WebmPacket {
            track_number,
            pts_ns,
            duration_ns: per_frame_dur,
            discard_padding_ns: frame_discard,
            is_keyframe: is_keyframe && idx == 0,
            bytes: frame_slice.to_vec(),
        }));
    }
    Ok(())
}

/// Split a Block/SimpleBlock payload according to Matroska lacing mode (0=none, 1=Xiph, 2=fixed, 3=EBML).
pub(crate) fn split_laced_frames<'a>(
    payload: &'a [u8],
    lacing: u8,
) -> Result<Vec<&'a [u8]>, WebmError> {
    if lacing == 0 {
        return Ok(vec![payload]);
    }
    let Some(&count_minus_1) = payload.first() else {
        return Err(WebmError::Malformed("missing lace frame count"));
    };
    let n_frames = usize::from(count_minus_1) + 1;
    if n_frames > MAX_WEBM_LACE_FRAMES {
        return Err(WebmError::TooLarge);
    }
    let mut pos = 1usize;
    let mut sizes = Vec::with_capacity(n_frames);

    match lacing {
        1 => {
            let mut sum = 0usize;
            for _ in 0..n_frames - 1 {
                let mut fsize = 0usize;
                loop {
                    let b = *payload
                        .get(pos)
                        .ok_or(WebmError::Malformed("truncated Xiph lace"))?;
                    pos += 1;
                    fsize = fsize
                        .checked_add(usize::from(b))
                        .ok_or(WebmError::TooLarge)?;
                    if fsize > payload.len() {
                        return Err(WebmError::Malformed("Xiph lace frame exceeds block"));
                    }
                    if b < 255 {
                        break;
                    }
                }
                sum = sum.checked_add(fsize).ok_or(WebmError::TooLarge)?;
                sizes.push(fsize);
            }
            let data_len = payload
                .len()
                .checked_sub(pos)
                .ok_or(WebmError::Malformed("Xiph lace bounds"))?;
            let last = data_len
                .checked_sub(sum)
                .ok_or(WebmError::Malformed("Xiph lace sum exceeds block"))?;
            sizes.push(last);
        }
        2 => {
            let data_len = payload.len() - pos;
            if data_len % n_frames != 0 {
                return Err(WebmError::Malformed("fixed lace size indivisible"));
            }
            let each = data_len / n_frames;
            sizes.resize(n_frames, each);
        }
        3 => {
            let mut sum = 0usize;
            let mut prev = 0i64;
            for i in 0..n_frames - 1 {
                let fsize_i64 = if i == 0 {
                    let (v, used) = read_vint_unsigned(&payload[pos..])?
                        .ok_or(WebmError::Malformed("truncated EBML lace size"))?;
                    pos += used;
                    i64::try_from(v).map_err(|_| WebmError::TooLarge)?
                } else {
                    let (delta, used) = read_vint_signed(&payload[pos..])?
                        .ok_or(WebmError::Malformed("truncated EBML lace delta"))?;
                    pos += used;
                    prev.checked_add(delta)
                        .ok_or(WebmError::Malformed("EBML lace delta overflow"))?
                };
                if fsize_i64 < 0 {
                    return Err(WebmError::Malformed("negative EBML lace frame size"));
                }
                let fsize = usize::try_from(fsize_i64).map_err(|_| WebmError::TooLarge)?;
                prev = fsize_i64;
                sum = sum.checked_add(fsize).ok_or(WebmError::TooLarge)?;
                if sum > payload.len().saturating_sub(pos) {
                    return Err(WebmError::Malformed("EBML lace sum exceeds block"));
                }
                sizes.push(fsize);
            }
            let data_len = payload.len() - pos;
            let last = data_len
                .checked_sub(sum)
                .ok_or(WebmError::Malformed("EBML lace sum exceeds block"))?;
            sizes.push(last);
        }
        _ => return Err(WebmError::Malformed("unknown lacing mode")),
    }

    let mut out = Vec::with_capacity(n_frames);
    for sz in sizes {
        let end = pos
            .checked_add(sz)
            .filter(|&e| e <= payload.len())
            .ok_or(WebmError::Malformed("lace slice bounds"))?;
        out.push(&payload[pos..end]);
        pos = end;
    }
    Ok(out)
}
