use super::*;
use makepad_zune_png::makepad_zune_core::{bit_depth::BitDepth, options::EncoderOptions};
use std::sync::Arc;

fn png(width: usize, height: usize, rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let options = EncoderOptions::new(width, height, ColorSpace::RGBA, BitDepth::Eight);
    makepad_zune_png::PngEncoder::new(rgba, options).encode(&mut out).unwrap();
    out
}

fn chunk(out: &mut Vec<u8>, tag: &[u8; 4], bytes: &[u8]) {
    out.extend((bytes.len() as u32).to_be_bytes());
    out.extend(tag);
    out.extend(bytes);
    let mut crc = !0u32;
    for &byte in tag.iter().chain(bytes) {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb88320 * (crc & 1));
        }
    }
    out.extend((!crc).to_be_bytes());
}

fn apng(colors: &[[u8; 4]]) -> Vec<u8> {
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    chunk(&mut out, b"IHDR", &[0, 0, 0, 2, 0, 0, 0, 2, 8, 6, 0, 0, 0]);
    let mut control = (colors.len() as u32).to_be_bytes().to_vec();
    control.extend(0u32.to_be_bytes());
    chunk(&mut out, b"acTL", &control);
    let mut seq = 0u32;
    for color in colors {
        let mut frame = seq.to_be_bytes().to_vec();
        seq += 1;
        for value in [2u32, 2, 0, 0] {
            frame.extend(value.to_be_bytes());
        }
        frame.extend([0, 5, 0, 100, 0, 0]);
        chunk(&mut out, b"fcTL", &frame);
        let file = png(2, 2, &color.repeat(4));
        let offset = file.windows(4).position(|w| w == b"IDAT").unwrap();
        let len = u32::from_be_bytes(file[offset - 4..offset].try_into().unwrap()) as usize;
        let pixels = &file[offset + 4..offset + 4 + len];
        if seq == 1 {
            chunk(&mut out, b"IDAT", pixels);
        } else {
            let mut data = seq.to_be_bytes().to_vec();
            seq += 1;
            data.extend(pixels);
            chunk(&mut out, b"fdAT", &data);
        }
    }
    chunk(&mut out, b"IEND", &[]);
    out
}

fn webp(colors: &[[u8; 4]]) -> Vec<u8> {
    fn riff(out: &mut Vec<u8>, name: &[u8; 4], data: &[u8]) {
        out.extend(name);
        out.extend((data.len() as u32).to_le_bytes());
        out.extend(data);
        if data.len() % 2 == 1 {
            out.push(0);
        }
    }
    let mut body = b"WEBP".to_vec();
    riff(&mut body, b"VP8X", &[0x12, 0, 0, 0, 1, 0, 0, 1, 0, 0]);
    riff(&mut body, b"ANIM", &[0; 6]);
    for color in colors {
        let mut bytes = Vec::new();
        makepad_webp::WebPEncoder::new(&mut bytes).encode(&color.repeat(4), 2, 2, makepad_webp::ColorType::Rgba8).unwrap();
        let mut frame = vec![0, 0, 0, 0, 0, 0, 1, 0, 0, 1, 0, 0, 50, 0, 0, 2];
        frame.extend(&bytes[12..]);
        riff(&mut body, b"ANMF", &frame);
    }
    let mut out = Vec::new();
    riff(&mut out, b"RIFF", &body);
    out
}

fn gif(colors: &[[u8; 4]]) -> Vec<u8> {
    let palette: Vec<_> = colors.iter().flat_map(|c| c[..3].iter().copied()).collect();
    let mut out = Vec::new();
    {
        let mut encoder = makepad_gif::Encoder::new(&mut out, 2, 2, &palette).unwrap();
        for index in 0..colors.len() {
            encoder.write_frame(&makepad_gif::Frame {
                width: 2, height: 2, delay: 5, buffer: vec![index as u8; 4].into(), ..Default::default()
            }).unwrap();
        }
    }
    out
}

#[test]
fn w2c_streaming_animated_image_avif_p3_and_decode_to_bounds() {
    let limits = Limits { max_decoded_bytes: 64 << 20, max_dimension: 8192, max_frames: 1 };
    let colors = [[255, 0, 0, 255], [0, 255, 0, 255], [128, 112, 13, 255], [0, 0, 255, 255]];
    for data in [gif(&colors), apng(&colors), webp(&colors)] {
        assert!(is_animated_image(&data));
        let first = decode_bounded(&data, 0, &limits).unwrap();
        assert_eq!(first.frames, [colors[0].repeat(4)]);
        // The atlas limit admits a single frame, yet all four are readable
        // in order. Never retain the animation's prior output frames.
        let mut decoder = Animation::new(Arc::from(data), 1, &limits).unwrap();
        assert_eq!(decoder.dimensions(), (1, 1));
        for expected in colors {
            let (rgba, duration) = decoder.next_frame().unwrap().unwrap();
            let resident = decoder.retained_frame_bytes().div_ceil(2 * 2 * 4) + 1;
            assert!((2..=3).contains(&resident));
            assert_eq!(rgba, expected);
            assert!((duration - 0.05).abs() < 1e-6);
        }
        assert!(decoder.next_frame().unwrap().is_none());
    }
    // Advance past the old 512-frame atlas ceiling.
    let mut long = Vec::new();
    {
        let mut encoder = makepad_gif::Encoder::new(&mut long, 2, 2, &[1, 2, 3, 4, 5, 6]).unwrap();
        for index in 0..513 {
            encoder.write_frame(&makepad_gif::Frame {
                width: 2, height: 2, delay: 1, buffer: vec![(index % 2) as u8; 4].into(), ..Default::default()
            }).unwrap();
        }
    }
    let mut stream = Animation::new(Arc::from(long), 0, &limits).unwrap();
    for index in 0..513 {
        let (pixels, _) = stream.next_frame().unwrap().unwrap();
        assert_eq!(pixels[0], if index % 2 == 0 { 1 } else { 4 });
        assert!(stream.retained_frame_bytes() + pixels.len() <= 3 * 2 * 2 * 4);
    }
    assert!(stream.next_frame().unwrap().is_none());

    let mut qoi = b"qoif".to_vec();
    qoi.extend(6000u32.to_be_bytes());
    qoi.extend(4000u32.to_be_bytes());
    qoi.extend([4, 0, 0xfe, 40, 100, 15]);
    let remaining = 6000 * 4000 - 1;
    qoi.resize(qoi.len() + remaining / 62, 0xfd);
    qoi.push(0xc0 + (remaining % 62) as u8 - 1);
    qoi.extend([0, 0, 0, 0, 0, 0, 0, 1]);
    let image = decode_bounded(&qoi, 512, &limits).unwrap();
    assert_eq!((image.width, image.height), (512, 341));
    assert_eq!(image.frames[0], [40, 100, 15, 255].repeat(512 * 341));
    qoi[4..8].copy_from_slice(&u32::MAX.to_be_bytes());
    assert!(decode_bounded(&qoi, 512, &limits).is_err());

    let mono = avif(true);
    assert_eq!(detect_image_format(&mono), Some("avif"));
    assert_eq!(image_size_by_data(&mono, Path::new("")).unwrap(), (8, 8));
    assert_eq!(decode_bounded(&mono, 4, &limits).unwrap().frames[0], [128, 128, 128, 255].repeat(16));
    let mut file = avif(false);
    let picture = decode_bounded(&file, 0, &limits).unwrap();
    assert_eq!((picture.width, picture.height), (128, 64));
    assert_eq!(&picture.frames[0][0..4], &[0, 0, 0, 255]);
    assert_eq!(&picture.frames[0][64 * 4..65 * 4], &[255; 4]);
    for end in 0..file.len() {
        assert!(decode_bounded(&file[..end], 0, &limits).is_err());
    }
    let loc = file.windows(4).position(|w| w == b"iloc").unwrap();
    file[loc + 18..loc + 22].copy_from_slice(&u32::MAX.to_be_bytes());
    assert!(decode_bounded(&file, 0, &limits).is_err());

    let mut huge = png(1, 1, &[0; 4]);
    huge[16..20].copy_from_slice(&9000u32.to_be_bytes());
    assert!(matches!(decode_bounded(&huge, 0, &limits), Err(ImageError::DimensionsTooLarge { .. })));

    let source = png(2, 1, &[200, 80, 60, 170].repeat(2));
    let mut tagged = source[..33].to_vec();
    chunk(&mut tagged, b"cICP", &[12, 13, 0, 1]);
    tagged.extend(&source[33..]);
    let sample = decode_bounded(&tagged, 0, &limits).unwrap().into_first_frame();
    assert!(sample[0] > 210 && sample[1] < 75 && sample[2] < 60 && sample[3] == 170, "{sample:?}");
    assert_eq!(decode_bounded(&tagged, 1, &limits).unwrap().frames[0], sample[..4]);
}

#[test]
fn png_rows_match_a_full_decode_and_reject_truncation() {
    let (width, height) = (333, 110);
    let pixels: Vec<_> = (0..width * height * 4).map(|i| (i / 9 + i * 19) as u8).collect();
    let file = png(width, height, &pixels);
    let scale = bounded::Scale::new(width, height, 79, &Limits::DEFAULT).unwrap();
    let limits = Limits { max_decoded_bytes: 79 * 79 * 4, ..Limits::DEFAULT };
    let decoded = decode_bounded(&file, 79, &limits).unwrap();
    assert_eq!(decoded.frames[0], scale.rgba(pixels));
    assert!(decode_bounded(&file[..file.len() - 15], 79, &limits).is_err());
}

fn avif(mono: bool) -> Vec<u8> {
    fn atom(tag: &[u8; 4], bytes: &[u8]) -> Vec<u8> {
        let mut out = ((bytes.len() + 8) as u32).to_be_bytes().to_vec();
        out.extend(tag);
        out.extend(bytes);
        out
    }
    let (width, height) = if mono { (8u32, 8u32) } else { (128, 64) };
    // Main profile, reduced still, 16-bit dimension fields. No optional
    // coding tools. BT.709, full-range for monochrome.
    let mut bits = Vec::new();
    let mut push = |v: u32, n: u32| {
        bits.extend((0..n).rev().map(|bit| ((v >> bit) & 1) as u8));
    };
    push(3, 5);
    push(0, 5);
    push(255, 8);
    push(width - 1, 16);
    push(height - 1, 16);
    push(0, 7);
    push(u32::from(mono), 1);
    push(1, 1);
    push(0x010101, 24);
    push(u32::from(mono), 1);
    if !mono {
        push(0, 3);
    }
    push(1, 2);
    bits.resize(bits.len().next_multiple_of(8), 0);
    let mut coded = vec![0x0a, (bits.len() / 8) as u8];
    coded.extend(bits.chunks_exact(8).map(|byte| byte.iter().fold(0, |v, b| (v << 1) | b)));
    if mono {
        // Lossless 8x8, no partition, skip, DC.
        coded.extend([0x32, 3, 0x90, 0, 0x92]);
    } else {
        // Two DC superblocks in the workspace AV1 codec's literal format.
        coded.extend([0x32, 12, 0x80, 0, 0, 0, 0, 16, 128, 128, 235, 128, 128, 0]);
    }

    let mut file = atom(b"ftyp", b"avif\0\0\0\0mif1avif");
    let offset = file.len() + 8;
    file.extend(atom(b"mdat", &coded));
    let mut meta = vec![0; 4];
    meta.extend(atom(b"hdlr", b"\0\0\0\0\0\0\0\0pict\0\0\0\0\0\0\0\0\0\0\0\0\0"));
    meta.extend(atom(b"pitm", &[0, 0, 0, 0, 0, 7]));
    let mut loc = vec![0, 0, 0, 0, 0x44, 0, 0, 1, 0, 7, 0, 0, 0, 1];
    loc.extend((offset as u32).to_be_bytes());
    loc.extend((coded.len() as u32).to_be_bytes());
    meta.extend(atom(b"iloc", &loc));
    let mut info = vec![0, 0, 0, 0, 0, 1];
    info.extend(atom(b"infe", b"\x02\0\0\0\0\x07\0\0av01\0"));
    meta.extend(atom(b"iinf", &info));
    let mut ispe = vec![0; 4];
    ispe.extend(width.to_be_bytes());
    ispe.extend(height.to_be_bytes());
    let mut properties = atom(b"ispe", &ispe);
    properties.extend(atom(b"av1C", &[0x81, 0, if mono { 0x1c } else { 0x0c }, 0]));
    let mut iprp = atom(b"ipco", &properties);
    iprp.extend(atom(b"ipma", &[0, 0, 0, 0, 0, 0, 0, 1, 0, 7, 2, 1, 0x82]));
    meta.extend(atom(b"iprp", &iprp));
    file.extend(atom(b"meta", &meta));
    file
}

#[test]
fn jpeg_mcu_rows_downscale_odd_edges_and_restart_intervals() {
    let (width, height) = (97, 63);
    let rgb: Vec<u8> = (0..width * height).flat_map(|i| {
        let value = (i / width + i % width) as u8;
        [value, value + 20, value + 50]
    }).collect();
    for sampling in [jpeg_encoder::SamplingFactor::R_4_2_0, jpeg_encoder::SamplingFactor::R_4_4_4] {
        let mut bytes = Vec::new();
        let mut encoder = jpeg_encoder::Encoder::new(&mut bytes, 95);
        encoder.set_restart_interval(5);
        encoder.set_sampling_factor(sampling);
        encoder.encode(&rgb, width as u16, height as u16, jpeg_encoder::ColorType::Rgb).unwrap();
        let full = decode_jpg(&bytes, &Limits::DEFAULT).unwrap().into_first_frame();
        let limits = Limits { max_decoded_bytes: 4096, ..Limits::DEFAULT };
        let decoded = decode_bounded(&bytes, 31, &limits).unwrap();
        let reference = bounded::Scale::new(width, height, 31, &limits).unwrap().rgba(full);
        assert_eq!((decoded.width, decoded.height), (31, 20));
        for (out, want) in decoded.frames[0].iter().zip(reference) {
            assert!(out.abs_diff(want) <= 2, "{out} vs {want}");
        }
        assert!(decode_bounded(&bytes[..bytes.len() - 3], 31, &limits).is_err());
    }
}

#[test]
fn lossless_qoi_backing_keeps_alpha_and_color() {
    let source = [0, 0, 0, 255, 0, 0, 0, 255, 0, 1, 0, 255, 11, 12, 12, 255, 73, 82, 91, 0, 12, 34, 56, 128].repeat(4);
    let data = encode_qoi_rgba(12, 2, &source).unwrap();
    assert_eq!(decode_bounded(&data, 0, &Limits::DEFAULT).unwrap().frames[0], source);
    let bounded = bound_rgba(12, 2, source.clone(), 5, &Limits::DEFAULT).unwrap().into_first_frame();
    assert_eq!(decode_bounded(&data, 5, &Limits::DEFAULT).unwrap().frames[0], bounded);
    assert!(matches!(encode_qoi_rgba(1, 2, &source), Err(ImageError::InvalidPixelAlignment(_))));
}

#[test]
fn rgb_matrix_profiles_and_cicp_precedence() {
    // Linear sRGB with D50-adapted colorants and shared identity TRC.
    let mut icc = vec![0; 128];
    icc[16..24].copy_from_slice(b"RGB XYZ ");
    icc.extend(6u32.to_be_bytes());
    for (i, name) in [b"rXYZ", b"gXYZ", b"bXYZ", b"rTRC", b"gTRC", b"bTRC"].iter().enumerate() {
        icc.extend(*name);
        icc.extend((204 + 20 * (i as u32).min(3)).to_be_bytes());
        icc.extend(if i < 3 { 20u32 } else { 12u32 }.to_be_bytes());
    }
    for xyz in [[0.43607, 0.22249, 0.01392], [0.38515, 0.71687, 0.09710], [0.14307, 0.06061, 0.71410]] {
        icc.extend(b"XYZ \0\0\0\0");
        for value in xyz {
            icc.extend(((value * 65536.) as i32).to_be_bytes());
        }
    }
    icc.extend(b"curv\0\0\0\0\0\0\0\0");
    let len = icc.len() as u16;
    icc[..4].copy_from_slice(&u32::from(len).to_be_bytes());
    let mut compressed = b"ICC\0\0\x78\x01\x01".to_vec();
    compressed.extend(len.to_le_bytes());
    compressed.extend((!len).to_le_bytes());
    compressed.extend(&icc);
    let (a, b) = icc.iter().fold((1u32, 0u32), |(a, b), &v| {
        let a = (a + u32::from(v)) % 65521;
        (a, (b + a) % 65521)
    });
    compressed.extend(((b << 16) | a).to_be_bytes());

    let rgba = [128, 128, 128, 63];
    let file = png(1, 1, &rgba);
    let mut profiled = file[..33].to_vec();
    chunk(&mut profiled, b"iCCP", &compressed);
    let mut with_srgb = profiled.clone();
    chunk(&mut with_srgb, b"cICP", &[1, 13, 0, 1]);
    with_srgb.extend(&file[33..]);
    profiled.extend(&file[33..]);
    let converted = decode_bounded(&profiled, 0, &Limits::DEFAULT).unwrap().into_first_frame();
    assert_eq!(converted, [188, 188, 188, 63]);
    assert_eq!(decode_bounded(&with_srgb, 0, &Limits::DEFAULT).unwrap().frames[0], rgba);
    let mut rec2020 = file[..33].to_vec();
    chunk(&mut rec2020, b"cICP", &[9, 14, 0, 1]);
    rec2020.extend(&file[33..]);
    let mut saturated = [196, 128, 50, 127];
    convert_to_srgb(&rec2020, &mut saturated);
    assert!(saturated[0] > 220 && saturated[2] < 50 && saturated[3] == 127);
}

#[test]
fn bmp_rows_use_padding_and_reject_missing_pixels() {
    let mut bytes = vec![0; 54];
    bytes[..2].copy_from_slice(b"BM");
    bytes[2..6].copy_from_slice(&78u32.to_le_bytes());
    bytes[10..14].copy_from_slice(&54u32.to_le_bytes());
    bytes[14..18].copy_from_slice(&40u32.to_le_bytes());
    bytes[18..22].copy_from_slice(&3u32.to_le_bytes());
    bytes[22..26].copy_from_slice(&2u32.to_le_bytes());
    bytes[26..30].copy_from_slice(&[1, 0, 24, 0]);
    for gray in [100, 200] {
        bytes.extend([0, gray, gray].repeat(3));
        bytes.extend([0; 3]);
    }
    let limits = Limits { max_decoded_bytes: 4, ..Limits::DEFAULT };
    assert_eq!(decode_bounded(&bytes, 1, &limits).unwrap().frames[0], [150, 150, 0, 255]);
    assert!(decode_bounded(&bytes[..76], 1, &limits).is_err());
}
