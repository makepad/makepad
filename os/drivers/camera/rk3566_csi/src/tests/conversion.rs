//! Gate 4: raw frames to RGB8 and NV12.

use super::*;
use crate::convert::level;

const SIZES: [OutputSize; 3] = [OutputSize::W320H180, OutputSize::W480H270, OutputSize::W640H360];
const ORDERS: [BayerOrder; 4] = [BayerOrder::Rggb, BayerOrder::Grbg, BayerOrder::Gbrg, BayerOrder::Bggr];
const PLAIN: Conversion =
    Conversion { size: OutputSize::W320H180, bayer: BayerOrder::Rggb, packed: None, correction: Correction::NONE };

/// A frame of 16-bit pixels, `stride` pixels apart. Its padding holds a value that must not be read.
fn raw_frame(stride: usize, value: impl Fn(usize, usize) -> u16) -> (FrameLayout, Vec<u8>) {
    let mut raw = std::vec![0xff; stride * 2 * 1080];
    for (y, line) in raw.chunks_exact_mut(stride * 2).enumerate() {
        for (x, pixel) in line[..3840].chunks_exact_mut(2).enumerate() {
            pixel.copy_from_slice(&value(x, y).to_le_bytes());
        }
    }
    (FrameLayout { size: FrameSize::Full1080, format: PixelFormat::Raw10In16, stride: stride as u32 * 2 }, raw)
}

fn rgb((layout, raw): &(FrameLayout, Vec<u8>), conversion: &Conversion) -> Vec<u8> {
    let mut out = std::vec![0; conversion.size.rgb8_bytes()];
    raw10_to_rgb8(raw, layout, conversion, &mut out).unwrap();
    out
}

/// NV12 by the definition: full-range BT.601 rounded from 8 fraction bits, chroma from the mean of 2x2 pixels.
fn nv12_of(rgb: &[u8], size: OutputSize, target: &Nv12Layout, out: &mut [u8]) {
    let (width, stride) = (size.width(), target.stride as usize);
    let pixel = |x: usize, y: usize| -> [f64; 3] { core::array::from_fn(|colour| rgb[(y * width + x) * 3 + colour].into()) };
    let mix = |[r, g, b]: [f64; 3], [kr, kg, kb]: [f64; 3]| (kr * r + kg * g + kb * b) / 256.0;
    for y in 0..size.lines() {
        for x in 0..width {
            out[y * stride + x] = (mix(pixel(x, y), [77.0, 150.0, 29.0]) + 0.5).floor() as u8;
        }
    }
    for y in 0..size.lines() / 2 {
        for x in 0..width / 2 {
            let four = [(0, 0), (1, 0), (0, 1), (1, 1)].map(|(dx, dy)| pixel(x * 2 + dx, y * 2 + dy));
            let mean = core::array::from_fn(|colour| four.iter().map(|pixel| pixel[colour]).sum::<f64>() / 4.0);
            for (at, factors) in [[-43.0, -85.0, 128.0], [128.0, -107.0, -21.0]].into_iter().enumerate() {
                let value = (mix(mean, factors) + 0.5).floor() + 128.0;
                out[target.chroma_offset as usize + y * stride + x * 2 + at] = value.clamp(0.0, 255.0) as u8;
            }
        }
    }
}

/// Converts to NV12 with padding, and checks it against the RGB8 frame `rgb`. Nothing else may change.
fn check_nv12((layout, raw): &(FrameLayout, Vec<u8>), conversion: &Conversion, rgb: &[u8]) {
    let size = conversion.size;
    let stride = size.width() as u32 + 64;
    let target = Nv12Layout { stride, chroma_offset: stride * (size.lines() as u32 + 12) };
    let mut out = std::vec![0xa5; target.bytes(size).unwrap() + 100];
    let mut expected = out.clone();
    raw10_to_nv12(raw, layout, conversion, &target, &mut out).unwrap();
    nv12_of(rgb, size, &target, &mut expected);
    assert!(out == expected, "{size:?}");

    // The same from copies of its blocks, which are in order and leave nothing out.
    out.fill(0xa5);
    let (mut block, mut end) = (std::vec![0; BLOCK_LINES * layout.stride as usize], 0);
    let read = |at: usize, to: &mut [u8]| {
        assert!(at >= end && at % layout.stride as usize == 0);
        to.copy_from_slice(&raw[at..][..to.len()]);
        end = at + to.len();
    };
    raw10_to_nv12_copied(read, &mut block, layout, conversion, &target, &mut out).unwrap();
    assert!(out == expected && end == layout.extent().unwrap() as usize, "{size:?}");
}

#[test]
fn uniform_raw_gives_equal_colours() {
    // A uniform 100 gives (100, 100, 100) before the conversion to 8 bits, green is not doubled.
    for samples in [9, 18, 4, 8] {
        assert_eq!(level(100 * samples, samples, 0, 256), 100);
    }
    assert_eq!(SIZES.map(OutputSize::rgb8_bytes), [172_800, 388_800, 691_200]);
    let raw = raw_frame(1952, |_, _| 100);
    for size in SIZES {
        let conversion = Conversion { size, ..PLAIN };
        let out = rgb(&raw, &conversion);
        assert!(out.iter().all(|&byte| byte == 25));
        check_nv12(&raw, &conversion, &out);
    }
}

#[test]
fn levels_match_the_arithmetic_of_the_specification() {
    // Sum, subtract the black level times the samples, clamp, divide, multiply, saturate: for every sum there is.
    for samples in [4u32, 8, 9, 18] {
        for (black, gain) in [(0, 256), (64, 300), (1023, 256), (17, 1024), (0, u16::MAX)] {
            for sum in 0..=1023 * samples {
                let mean = u64::from(sum.saturating_sub(u32::from(black) * samples) / samples);
                let expected = (mean * u64::from(gain) / 256).min(1023);
                assert_eq!(u64::from(level(sum, samples, black, gain)), expected);
            }
        }
    }
}

#[test]
fn colour_cards_come_out_right_in_every_bayer_order() {
    // A red, a green and a blue card side by side. The card's own colour reads 800, the other two 40.
    let card = |x: usize| x / 640;
    for (order, colours) in ORDERS.into_iter().zip([[0, 1, 1, 2], [1, 0, 2, 1], [1, 2, 0, 1], [2, 1, 1, 0]]) {
        let raw = raw_frame(1920, |x, y| if colours[y % 2 * 2 + x % 2] == card(x) { 800 } else { 40 });
        for size in SIZES {
            let conversion = Conversion { size, bayer: order, ..PLAIN };
            let out = rgb(&raw, &conversion);
            for line in out.chunks_exact(size.width() * 3) {
                for (x, pixel) in line.chunks_exact(3).enumerate() {
                    // At the edge of a card an output pixel may cover two of them.
                    let raw_x = x * 1920 / size.width();
                    if card(raw_x) == card((raw_x + 5).min(1919)) && card(raw_x.saturating_sub(2)) == card(raw_x) {
                        let expected: [u8; 3] = core::array::from_fn(|colour| if colour == card(raw_x) { 200 } else { 10 });
                        assert_eq!(pixel, expected, "{order:?} {size:?} {x}");
                    }
                }
            }
            check_nv12(&raw, &conversion, &out);
        }
    }
}

#[test]
fn corrections_apply_per_colour() {
    let raw = raw_frame(1920, |x, y| [[400, 200], [240, 80]][y % 2][x % 2]);
    let correction = Correction { black: [64, 20, 100], gain: [512, 128, 256] };
    for size in SIZES {
        let conversion = Conversion { size, ..PLAIN };
        assert!(rgb(&raw, &conversion).chunks_exact(3).all(|pixel| pixel == [100, 55, 20]));
        // (400 - 64) * 2, (220 - 20) / 2 and 80 below its black level.
        assert!(rgb(&raw, &Conversion { correction, ..conversion }).chunks_exact(3).all(|pixel| pixel == [168, 25, 0]));
    }
}

#[test]
fn each_raw_pixel_reaches_only_its_own_output_pixels() {
    let lit = |raw: &(FrameLayout, Vec<u8>), size| {
        let out = rgb(raw, &Conversion { size, ..PLAIN });
        out.iter().enumerate().filter(|(_, byte)| **byte != 0).map(|(at, byte)| (at, *byte)).collect::<Vec<_>>()
    };
    // One red sample of 900 in the middle quad of the last 6x6 block, which is the first quad of a 4x4 block.
    let raw = raw_frame(1920, |x, y| if (x, y) == (1916, 1076) { 900 } else { 0 });
    // 900 / 9 = 100 for the whole block, and the same for each of its four quarters, which share the quad.
    assert_eq!(lit(&raw, OutputSize::W320H180), [((179 * 320 + 319) * 3, 25)]);
    assert_eq!(lit(&raw, OutputSize::W480H270), [((269 * 480 + 479) * 3, 56)]);
    let at = |x: usize, y: usize| ((y * 640 + x) * 3, 25);
    assert_eq!(lit(&raw, OutputSize::W640H360), [at(638, 358), at(639, 358), at(638, 359), at(639, 359)]);

    // A blue sample in a corner quad belongs to one quarter alone, with weight 4.
    let raw = raw_frame(1920, |x, y| if (x, y) == (7, 1) { 900 } else { 0 });
    assert_eq!(lit(&raw, OutputSize::W640H360), [(2 * 3 + 2, 100)]);
    assert_eq!(lit(&raw, OutputSize::W480H270), [(3 + 2, 56)]);
    assert_eq!(lit(&raw, OutputSize::W320H180), [(3 + 2, 25)]);
}

#[test]
fn packed_frames_convert_like_unpacked_ones_in_either_order() {
    let value = |x: usize, y: usize| ((x * 7 + y * 13 + x * y) % 1024) as u16;
    let raw = raw_frame(1920, value);
    let layout = FrameLayout { size: FrameSize::Full1080, format: PixelFormat::Raw10Packed, stride: 2432 };
    for order in [PackedRaw10Order::MipiCsi2, PackedRaw10Order::LittleEndian] {
        let mut packed = std::vec![0xff; 2432 * 1080];
        for (y, line) in packed.chunks_exact_mut(2432).enumerate() {
            for (group, bytes) in line[..2400].chunks_exact_mut(5).enumerate() {
                let pixels: [u16; 4] = core::array::from_fn(|n| value(group * 4 + n, y));
                match order {
                    PackedRaw10Order::MipiCsi2 => {
                        bytes[4] = 0;
                        for (n, pixel) in pixels.into_iter().enumerate() {
                            bytes[n] = (pixel >> 2) as u8;
                            bytes[4] |= ((pixel & 3) as u8) << (2 * n);
                        }
                    }
                    PackedRaw10Order::LittleEndian => {
                        let bits = pixels.into_iter().rev().fold(0u64, |bits, pixel| bits << 10 | u64::from(pixel));
                        bytes.copy_from_slice(&bits.to_le_bytes()[..5]);
                    }
                }
            }
        }
        let packed = (layout, packed);
        for size in SIZES {
            let conversion = Conversion { size, packed: Some(order), ..PLAIN };
            assert!(rgb(&packed, &conversion) == rgb(&raw, &conversion), "{order:?} {size:?}");
        }
        let mut out = std::vec![0; PLAIN.size.rgb8_bytes()];
        assert_eq!(raw10_to_rgb8(&packed.1, &layout, &PLAIN, &mut out), Err(ConvertError::PackedOrderUnknown));
    }
    check_nv12(&raw, &PLAIN, &rgb(&raw, &PLAIN));
}

#[test]
fn unfit_frames_are_not_converted() {
    let (layout, mut raw) = raw_frame(1920, |_, _| 1);
    let size = PLAIN.size;
    let mut out = std::vec![7; size.rgb8_bytes()];
    let mut convert = |raw: &[u8], layout: FrameLayout, len: usize| {
        let result = raw10_to_rgb8(raw, &layout, &PLAIN, &mut out[..len]);
        assert!(result == Err(ConvertError::SampleRange) || out.iter().all(|byte| *byte == 7));
        result
    };
    let full = size.rgb8_bytes();
    for bad in [FrameLayout { stride: 3844, ..layout }, FrameLayout::unpadded(FrameSize::Hd720, PixelFormat::Raw10In16)] {
        assert_eq!(convert(&raw, bad, full), Err(ConvertError::Layout));
    }
    assert_eq!(convert(&raw[1..], layout, full), Err(ConvertError::RawLength));
    assert_eq!(convert(&raw, layout, full - 3), Err(ConvertError::OutputLength));

    let target = Nv12Layout::unpadded(size);
    assert_eq!(target.bytes(size), Some(86_400));
    let mut nv12 = std::vec![7; 86_399];
    let mut convert_nv12 = |target| raw10_to_nv12(&raw, &layout, &PLAIN, &target, &mut nv12);
    assert_eq!(convert_nv12(target), Err(ConvertError::OutputLength));
    for bad in [Nv12Layout { stride: 318, ..target }, Nv12Layout { chroma_offset: 320 * 180 - 1, ..target }] {
        assert_eq!(convert_nv12(bad), Err(ConvertError::Nv12Layout));
    }
    let mut short = std::vec![0; BLOCK_LINES * 3840 - 1];
    let never = |_: usize, _: &mut [u8]| panic!("nothing is read");
    assert_eq!(raw10_to_nv12_copied(never, &mut short, &layout, &PLAIN, &target, &mut nv12), Err(ConvertError::BlockLength));
    assert!(nv12.iter().all(|byte| *byte == 7));

    // A value in [15:6] instead of [9:0].
    let last = raw.len() - 2;
    raw[last..].copy_from_slice(&(1u16 << 6 | 1 << 10).to_le_bytes());
    assert_eq!(convert(&raw, layout, full), Err(ConvertError::SampleRange));
}
