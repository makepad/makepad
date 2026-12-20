//! Slice 1 integration tests (part 3): `decode_audio_data` (WAV + resampling, Ogg Opus,
//! FLAC, corrupt input, byte quota), `OfflineRenderEngine` suspend/resume, and
//! `RealtimeAudioRenderer` odd-callback residual FIFO + DAC rate adaptation.

use makepad_opus::{Bandwidth, Channels as OpusChannels, Encoder as OpusEncoder, EncoderConfig, FrameSize};
use makepad_web_audio::{
    apply_blackman_window, decode_audio_data, AudioContextController, AudioError, AudioLimits,
    EdgeTarget, FftPlan, GraphCommand, GraphEdge, NodeId, NodeKind, NodeSpec,
    OfflineRenderEngine, OfflineStepResult, ParamIndex, WebAudioPolicy,
};
use std::f64::consts::PI;

fn assert_near(actual: f32, expected: f32, tol: f32, label: &str) {
    assert!(
        (actual - expected).abs() <= tol,
        "{label}: actual={actual}, expected={expected}, diff={} (tol={tol})",
        (actual - expected).abs()
    );
}

/// Build a valid 16-bit PCM WAV file in memory.
fn build_pcm16_wav(sample_rate: u32, channels: u16, frames: usize, freq_hz: f64) -> Vec<u8> {
    let data_bytes = frames * (channels as usize) * 2;
    let mut out = Vec::with_capacity(44 + data_bytes);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&((36 + data_bytes) as u32).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    let byte_rate = sample_rate * (channels as u32) * 2;
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&(channels * 2).to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data_bytes as u32).to_le_bytes());
    for i in 0..frames {
        let s = (0.75 * (2.0 * PI * freq_hz * i as f64 / sample_rate as f64).sin()) as f32;
        let q = (s * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
        for c in 0..channels {
            let v = if c == 0 { q } else { -q };
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
    out
}

fn ogg_crc32(data: &[u8]) -> u32 {
    let mut crc = 0u32;
    for &b in data {
        crc ^= (b as u32) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ 0x04c1_1db7
            } else {
                crc << 1
            };
        }
    }
    crc
}

fn push_ogg_page(out: &mut Vec<u8>, flags: u8, granule: u64, serial: u32, seq: u32, packets: &[&[u8]]) {
    let mut lacing = Vec::new();
    for p in packets {
        let mut rem = p.len();
        while rem >= 255 {
            lacing.push(255u8);
            rem -= 255;
        }
        lacing.push(rem as u8);
    }
    let start = out.len();
    out.extend_from_slice(b"OggS");
    out.push(0);
    out.push(flags);
    out.extend_from_slice(&granule.to_le_bytes());
    out.extend_from_slice(&serial.to_le_bytes());
    out.extend_from_slice(&seq.to_le_bytes());
    let crc_off = out.len();
    out.extend_from_slice(&[0; 4]);
    out.push(lacing.len() as u8);
    out.extend_from_slice(&lacing);
    for p in packets {
        out.extend_from_slice(p);
    }
    let crc = ogg_crc32(&out[start..]);
    out[crc_off..crc_off + 4].copy_from_slice(&crc.to_le_bytes());
}

/// Encode a 48 kHz mono sine wave into a valid RFC 7845 Ogg-Opus stream using `makepad-opus`.
fn build_ogg_opus_sine(
    num_packets: usize, freq_hz: f64, pre_skip: u16, gain_q8: i16, end_trim: u64,
) -> Vec<u8> {
    let mut enc = OpusEncoder::new(EncoderConfig {
        channels: OpusChannels::Mono,
        bandwidth: Bandwidth::Full,
        frame: FrameSize::Ms20,
        bitrate: 64_000,
    });
    let frame_len = 960usize;

    // OpusHead (19 bytes)
    let mut head = Vec::with_capacity(19);
    head.extend_from_slice(b"OpusHead");
    head.push(1); // version
    head.push(1); // channels = mono
    head.extend_from_slice(&pre_skip.to_le_bytes());
    head.extend_from_slice(&48_000u32.to_le_bytes());
    head.extend_from_slice(&gain_q8.to_le_bytes()); // output gain
    head.push(0); // channel mapping family

    // OpusTags
    let mut tags = Vec::new();
    tags.extend_from_slice(b"OpusTags");
    tags.extend_from_slice(&4u32.to_le_bytes());
    tags.extend_from_slice(b"test");
    tags.extend_from_slice(&0u32.to_le_bytes());

    let mut ogg = Vec::new();
    push_ogg_page(&mut ogg, 0x02, 0, 0x1234_5678, 0, &[&head]);
    push_ogg_page(&mut ogg, 0x00, 0, 0x1234_5678, 1, &[&tags]);

    let mut pcm = vec![0.0f32; frame_len];
    let mut pkt_buf = [0u8; 1500];
    let mut granule = 0u64;
    for p in 0..num_packets {
        for i in 0..frame_len {
            let t = (p * frame_len + i) as f64 / 48_000.0;
            pcm[i] = 0.6 * (2.0 * PI * freq_hz * t).sin() as f32;
        }
        let n_bytes = enc.encode(&pcm, &mut pkt_buf);
        granule += frame_len as u64;
        let flags = if p + 1 == num_packets { 0x04 } else { 0x00 };
        if p + 1 == num_packets {
            granule -= end_trim;
        }
        push_ogg_page(
            &mut ogg,
            flags,
            granule,
            0x1234_5678,
            (p + 2) as u32,
            &[&pkt_buf[..n_bytes]],
        );
    }
    ogg
}

fn dominant_freq_hz(samples: &[f32], sample_rate: f32) -> f64 {
    let n = samples.len().min(4096).next_power_of_two() / 2;
    let n = n.max(256).min(samples.len());
    let n = if n.is_power_of_two() { n } else { 2048 };
    let start = samples.len().saturating_sub(n);
    let plan = FftPlan::new(n).unwrap();
    let mut re = samples[start..start + n].to_vec();
    let mut im = vec![0.0f32; n];
    apply_blackman_window(&mut re);
    plan.forward(&mut re, &mut im);
    let peak_bin = (1..n / 2)
        .max_by(|&a, &b| {
            let ma = re[a] * re[a] + im[a] * im[a];
            let mb = re[b] * re[b] + im[b] * im[b];
            ma.partial_cmp(&mb).unwrap()
        })
        .unwrap();
    peak_bin as f64 * sample_rate as f64 / n as f64
}

#[test]
fn decode_audio_data_wav_flac_ogg_opus_mp3_and_resample() {
    let quota = AudioLimits::default().max_decoded_buffer_bytes;

    // 1. Valid 44.1 kHz stereo 1000 Hz WAV -> resampled to 48 kHz!
    let src_frames = 4410usize; // 0.1 s at 44.1 kHz
    let wav = build_pcm16_wav(44_100, 2, src_frames, 1000.0);
    let decoded = decode_audio_data(&wav, 48_000.0, quota, None).unwrap();
    assert_eq!(decoded.sample_rate(), 48_000.0);
    assert_eq!(decoded.number_of_channels(), 2);
    let expected_len = ((src_frames as f64) * 48_000.0 / 44_100.0).round() as usize;
    assert_eq!(decoded.length(), expected_len);
    let f_l = dominant_freq_hz(decoded.channel_data(0).unwrap(), 48_000.0);
    assert!(
        (f_l - 1000.0).abs() < 30.0,
        "resampled WAV pitch should be ~1000 Hz, got {f_l:.1} Hz"
    );
    // R channel was inverted phase of L.
    assert_near(
        decoded.channel_data(0).unwrap()[500],
        -decoded.channel_data(1).unwrap()[500],
        1e-4,
        "WAV stereo channel preservation",
    );

    // 2. Valid Ogg-Opus (48 kHz mono 880 Hz sine) -> decode and verify pitch & length.
    let pre_skip = makepad_opus::LOOKAHEAD as u16;
    let ogg_opus = build_ogg_opus_sine(8, 880.0, pre_skip, 0, 0);
    let op_dec = decode_audio_data(&ogg_opus, 48_000.0, quota, None).unwrap();
    assert_eq!(op_dec.sample_rate(), 48_000.0);
    assert_eq!(op_dec.number_of_channels(), 1);
    assert!(op_dec.length() >= 4096, "decoded Opus length={}", op_dec.length());
    assert_eq!(op_dec.length(), 8 * 960 - pre_skip as usize);
    let f_op = dominant_freq_hz(op_dec.channel_data(0).unwrap(), 48_000.0);
    assert!(
        (f_op - 880.0).abs() < 40.0,
        "decoded Ogg-Opus pitch should be ~880 Hz, got {f_op:.1} Hz"
    );

    // Pre-skip can span packets. The quota precedes the final granule trim.
    let trimmed = build_ogg_opus_sine(8, 880.0, pre_skip + 960, -256, 173);
    let needed = (op_dec.length() - 960) * 4;
    let result = decode_audio_data(&trimmed, 48_000.0, needed, None).unwrap();
    assert_eq!(result.length(), needed / 4 - 173);
    let gain = 10.0f32.powf(-1.0 / 20.0);
    for (i, &sample) in result.channel_data(0).unwrap().iter().enumerate() {
        assert_near(sample, op_dec.channel_data(0).unwrap()[960 + i] * gain, 1e-6, "Opus gain");
    }
    assert!(matches!(
        decode_audio_data(&trimmed, 48_000.0, needed - 1, None),
        Err(AudioError::Encoding(message)) if message == "decoded Ogg Opus exceeds buffer quota"
    ));

    // 3. Invalid garbage bytes -> AudioError::Encoding.
    assert!(matches!(
        decode_audio_data(b"not an audio file at all!!", 48_000.0, quota, None),
        Err(AudioError::Encoding(_))
    ));
    assert!(matches!(
        decode_audio_data(b"", 48_000.0, quota, None),
        Err(AudioError::Encoding(_))
    ));

    // 4. Valid minimal CBR MP3 frames (44.1 kHz, 128 kbps) -> decodes & resamples to 48 kHz!
    let mut mp3 = Vec::new();
    for _ in 0..8 {
        let mut frame = vec![0u8; 417];
        frame[..4].copy_from_slice(&0xfffb_9064u32.to_be_bytes());
        mp3.extend_from_slice(&frame);
    }
    let mp3_dec = decode_audio_data(&mp3, 48_000.0, quota, None).unwrap();
    assert_eq!(mp3_dec.sample_rate(), 48_000.0);
    assert!(mp3_dec.length() > 0);

    // 5. Truncated/corrupt FLAC header -> clean AudioError::Encoding (never panics).
    assert!(matches!(
        decode_audio_data(b"fLaC\x00\x01\x02corrupt", 48_000.0, quota, None),
        Err(AudioError::Encoding(_))
    ));

    // 6. A result over the byte quota rejects as EncodingError, the only rejection
    //    decodeAudioData defines for data it cannot turn into an AudioBuffer.
    assert!(matches!(
        decode_audio_data(&wav, 48_000.0, 1024, None),
        Err(AudioError::Encoding(_))
    ));
}

#[test]
fn offline_context_suspend_resume_and_realtime_residual_fifo() {
    let sr = 48_000.0f32;
    let limits = AudioLimits::default();

    // 1. OfflineAudioContext suspend at quantum 4 (512/48000 s), mutate Gain 1.0 -> 0.25, resume.
    {
        let mut off = OfflineRenderEngine::new(1, 1024, sr, limits).unwrap();
        let src = off.graph_mut().add_node(NodeSpec::ConstantSource).unwrap();
        let gain = off.graph_mut().add_node(NodeSpec::Gain).unwrap();
        if let NodeKind::ConstantSource(c) = &mut off.graph_mut().node_mut(src).unwrap().kind {
            c.offset.set_value(1.0);
            c.start(0.0).unwrap();
        }
        if let NodeKind::Gain(g) = &mut off.graph_mut().node_mut(gain).unwrap().kind {
            g.gain.set_value(1.0);
        }
        off.graph_mut()
            .connect(GraphEdge {
                src_node: src,
                src_output: 0,
                target: EdgeTarget::NodeInput { node: gain, input: 0 },
            })
            .unwrap();
        off.graph_mut()
            .connect(GraphEdge {
                src_node: gain,
                src_output: 0,
                target: EdgeTarget::NodeInput {
                    node: NodeId::DESTINATION,
                    input: 0,
                },
            })
            .unwrap();

        let susp_frame = off.add_suspend(512.0 / sr as f64).unwrap();
        assert_eq!(susp_frame, 512);
        off.start_rendering().unwrap();

        match off.step_quanta(100) {
            OfflineStepResult::Suspended { frame } => assert_eq!(frame, 512),
            other => panic!("expected Suspended at 512, got {other:?}"),
        }
        // Mutate gain at suspend boundary and resume!
        if let NodeKind::Gain(g) = &mut off.graph_mut().node_mut(gain).unwrap().kind {
            g.gain.set_value(0.25);
        }
        off.resume().unwrap();
        let buf = match off.step_quanta(100) {
            OfflineStepResult::Completed(b) => b,
            other => panic!("expected Completed, got {other:?}"),
        };
        let ch = buf.channel_data(0).unwrap();
        assert_eq!(ch.len(), 1024);
        for i in 0..512 {
            assert_near(ch[i], 1.0, 1e-6, "before suspend");
        }
        for i in 512..1024 {
            assert_near(ch[i], 0.25, 1e-6, "after suspend");
        }
    }

    // 2. RealtimeAudioRenderer residual FIFO with odd callback sizes (100, 333, 512, 1024)
    //    must yield glitch-free continuous 440 Hz sine phase!
    {
        let (mut ctrl, mut renderer) =
            AudioContextController::new_pair(sr, limits, WebAudioPolicy::AllowAll).unwrap();
        let osc = ctrl.create_node(NodeSpec::Oscillator).unwrap();
        ctrl.send(GraphCommand::ParamSetValue {
            node: osc,
            param: ParamIndex(0),
            value: 440.0,
        })
        .unwrap();
        ctrl.send(GraphCommand::SourceStart {
            node: osc,
            when: 0.0,
            offset: None,
            duration: None,
        })
        .unwrap();
        ctrl.connect(GraphEdge {
            src_node: osc,
            src_output: 0,
            target: EdgeTarget::NodeInput {
                node: NodeId::DESTINATION,
                input: 0,
            },
        })
        .unwrap();
        ctrl.set_running(true).unwrap();

        let callback_sizes = [100usize, 333, 512, 1024, 77, 255, 128];
        let mut combined_l = Vec::new();
        let mut combined_r = Vec::new();
        for &sz in &callback_sizes {
            let mut l = vec![0.0f32; sz];
            let mut r = vec![0.0f32; sz];
            assert!(renderer.render_add(48_000, 0, &mut l, &mut r));
            combined_l.extend_from_slice(&l);
            combined_r.extend_from_slice(&r);
        }

        for (i, (&sl, &sr_val)) in combined_l.iter().zip(combined_r.iter()).enumerate() {
            let expected = (2.0 * PI * 440.0 * i as f64 / sr as f64).sin() as f32;
            assert_near(sl, expected, 1e-4, "realtime residual FIFO L phase");
            assert_near(sr_val, expected, 1e-4, "realtime residual FIFO R phase");
        }
        assert!(ctrl.telemetry().rendered_frames() >= combined_l.len() as u64);

        // Verify node removal retires Box<GraphNode> cleanly back to JS thread and close halts render.
        ctrl.remove_node(osc).unwrap();
        let mut l = [0.0f32; 128];
        let mut r = [0.0f32; 128];
        assert!(renderer.render_add(48_000, 0, &mut l, &mut r));
        assert!(ctrl.drain_retired() >= 1, "retired node must be reclaimed on JS thread");

        ctrl.close().unwrap();
        assert!(!renderer.render_add(48_000, 0, &mut l, &mut r));
    }

    // 3. RealtimeAudioRenderer DAC rate adaptation (44.1 kHz device pulling 48 kHz context).
    {
        let (mut ctrl, mut renderer) =
            AudioContextController::new_pair(48_000.0, limits, WebAudioPolicy::AllowAll).unwrap();
        let osc = ctrl.create_node(NodeSpec::Oscillator).unwrap();
        ctrl.send(GraphCommand::ParamSetValue {
            node: osc,
            param: ParamIndex(0),
            value: 1000.0,
        })
        .unwrap();
        ctrl.send(GraphCommand::SourceStart {
            node: osc,
            when: 0.0,
            offset: None,
            duration: None,
        })
        .unwrap();
        ctrl.connect(GraphEdge {
            src_node: osc,
            src_output: 0,
            target: EdgeTarget::NodeInput {
                node: NodeId::DESTINATION,
                input: 0,
            },
        })
        .unwrap();
        ctrl.set_running(true).unwrap();

        let mut out_l = vec![0.0f32; 4096];
        let mut out_r = vec![0.0f32; 4096];
        assert!(renderer.render_add(44_100, 0, &mut out_l, &mut out_r));
        let freq = dominant_freq_hz(&out_l, 44_100.0);
        assert!(
            (freq - 1000.0).abs() < 30.0,
            "DAC resampled 48k->44.1k pitch should stay ~1000 Hz, got {freq:.1} Hz"
        );
    }
}
