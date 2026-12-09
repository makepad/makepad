//! Tests of the audio frames on the realtime wire (`FRFL` kinds 4 and 5) and the audio
//! control block.

use super::*;

#[test]
fn audio_wire_frame_roundtrip_and_validation() {
    let samples: Vec<f32> = (0..2 * 3).map(|i| i as f32 * 0.25 - 0.5).collect();
    for kind in [AudioFrameKind::Pcm16, AudioFrameKind::F32] {
        let header = AudioFrameHeader { kind, channels: 2, frames_per_ch: 3, sample_rate_hz: 48_000, frame_index: 9 };
        let bytes = encode_audio_frame(header, &f32_to_audio_payload(kind, &samples));
        assert_eq!(bytes.len(), FRAME_HEADER_LEN + 6 * kind.bytes_per_sample(), "{kind:?} length");
        assert_eq!(&bytes[0..4], b"FRFL");
        assert_eq!(bytes[4], kind as u8);
        assert!(is_frame_message(&bytes), "{kind:?} is a frame message");
        let (decoded, payload) = decode_audio_frame(&bytes).unwrap();
        assert_eq!(decoded, header, "{kind:?} header round trip");
        let back = audio_payload_to_f32(kind, payload);
        let tol = if kind == AudioFrameKind::F32 { 0.0 } else { 1.0 / 16384.0 };
        assert!(back.iter().zip(&samples).all(|(a, b)| (a - b).abs() <= tol), "{kind:?} samples {back:?}");
        assert!(matches!(decode_wire_frame(&bytes), Ok(WireFrame::Audio(h, _)) if h == header), "{kind:?} dispatch");
        // A video parser refuses the audio kinds outright.
        assert!(decode_frame(&bytes).is_err(), "{kind:?} is not a video frame");
        // Length mismatch both ways.
        assert!(decode_audio_frame(&bytes[..bytes.len() - 1]).is_err(), "{kind:?} short payload");
        let mut long = bytes.clone();
        long.push(0);
        assert!(decode_audio_frame(&long).is_err(), "{kind:?} long payload");
    }
    let header = |channels, frames_per_ch, sample_rate_hz| AudioFrameHeader {
        kind: AudioFrameKind::Pcm16, channels, frames_per_ch, sample_rate_hz, frame_index: 0,
    };
    for (channels, frames, rate) in [(0u8, 4u16, 48_000u32), (3, 4, 48_000), (1, 0, 48_000), (1, 4, 0)] {
        let payload = vec![0u8; usize::from(channels.max(1)) * usize::from(frames.max(1)) * 2];
        let err = decode_audio_frame(&encode_audio_frame(header(channels, frames, rate), &payload)).unwrap_err();
        assert!(matches!(err, AssetAiError::Params(_)), "channels {channels} frames {frames} rate {rate}");
    }
    let mono = encode_audio_frame(header(1, 4, 44_100), &[0u8; 8]);
    assert_eq!(decode_audio_frame(&mono).unwrap().0.channels, 1, "mono is accepted");
    // Video frames still dispatch to the video parser.
    let video = encode_frame(FrameHeader { kind: FrameKind::Gray8, width: 2, height: 1, frame_index: 1 }, &[1, 2]);
    assert!(matches!(decode_wire_frame(&video), Ok(WireFrame::Video(h, p)) if h.kind == FrameKind::Gray8 && p == [1, 2]));
    assert!(decode_wire_frame(&[0u8; 8]).is_err(), "short buffer");
    // PCM16 clamps out-of-range samples.
    assert_eq!(f32_to_audio_payload(AudioFrameKind::Pcm16, &[2.0, -2.0]), [0xff, 0x7f, 0x01, 0x80]);

    let msg = parse_client_message(
        r#"{"type":"control","output_encoding":"f32","audio":{"role":"bass+drums","cfg_musiccoca":2.0,
            "mirror_enabled":true,"style_tokens":[1,2,3,4,5,6,7,8,9,10,11,-1],"forced_silence":true,"max_queue_ms":0}}"#,
    )
    .unwrap();
    let ClientMessage::Control(update) = msg else { panic!("expected Control") };
    assert_eq!(update.output_encoding.as_deref(), Some("f32"));
    let audio = update.audio.expect("audio block parsed");
    assert_eq!(audio.role.as_deref(), Some("bass+drums"));
    assert_eq!(audio.cfg_musiccoca, Some(2.0));
    assert_eq!(audio.mirror_enabled, Some(true));
    assert_eq!(audio.style_tokens.as_ref().map(Vec::len), Some(12));
    assert_eq!(audio.forced_silence, Some(true));
    assert_eq!(audio.max_queue_ms, Some(0));
    assert_eq!(audio.offset_ms, None, "absent fields stay None");
    let plain = parse_client_message(r#"{"type":"control","prompt":"x"}"#).unwrap();
    assert!(matches!(plain, ClientMessage::Control(u) if u.audio.is_none()));
}
