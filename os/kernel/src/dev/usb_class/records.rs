//! The records the lists hand out, built from what a class driver parsed, and the sample
//! conversion between the table's `f32` audio and the drivers' S32 PCM (integers only).

use super::BLK_BLOCK;
use alloc::vec::Vec;
use makepad_os_core::abi::*;
use makepad_os_core::usb::{walk_config, ConfigItem};
use makepad_os_core::xhci::client::AttachedDevice;
use usb_audio::desc::AudioFunction;
use usb_midi::desc::MidiStreaming;
use usb_video::desc::{FrameDesc, PixelFormat, VideoFunction};

fn id_name<const N: usize>(what: &[u8], vendor: u16, product: u16) -> [u8; N] {
    let mut text = [0u8; 32];
    let hex = |v: u16, out: &mut [u8]| {
        for (i, o) in out.iter_mut().enumerate() {
            *o = b"0123456789abcdef"[usize::from(v >> (12 - 4 * i) & 15)];
        }
    };
    let n = what.len().min(20);
    text[..n].copy_from_slice(&what[..n]);
    text[n] = b' ';
    hex(vendor, &mut text[n + 1..n + 5]);
    text[n + 5] = b':';
    hex(product, &mut text[n + 6..n + 10]);
    usb_name(&text[..n + 10])
}

pub fn summary(id: u32, controller: u8, dev: &AttachedDevice<'_>) -> UsbDeviceSummary {
    let interfaces = dev.config_desc.get(4).copied().unwrap_or(0);
    UsbDeviceSummary {
        dev_id: id,
        controller,
        slot: dev.slot,
        speed: dev.speed as u8,
        depth: dev.route.depth,
        vendor: dev.desc.vendor,
        product: dev.desc.product,
        class: dev.desc.class,
        max_packet0: dev.desc.max_packet0,
        interfaces,
        configs: dev.desc.configs,
        root_port: dev.route.root_port,
        route: dev.route.string,
        usb_bcd: dev.desc.usb_bcd,
        name: id_name(b"usb", dev.desc.vendor, dev.desc.product),
        ..UsbDeviceSummary::default()
    }
}

/// Class, subclass and protocol of a device; of its first interface where the device descriptor
/// leaves them to the interfaces (0) or groups them (0xEF).
pub fn kind(dev: &AttachedDevice<'_>) -> [u8; 3] {
    let mut kind = [dev.desc.class, 0, 0];
    if matches!(dev.desc.class, 0 | 0xEF) {
        let mut first = true;
        walk_config(dev.config_desc, |item| if let (true, ConfigItem::Interface(i)) = (first, item) {
            first = false;
            kind = [i.class, i.subclass, i.protocol];
        });
    }
    kind
}

pub fn audio_info(id: u32, dev: &AttachedDevice<'_>, f: &AudioFunction) -> UsbAudioDeviceInfo {
    let mut info = UsbAudioDeviceInfo {
        dev_id: id,
        vendor: dev.desc.vendor,
        product: dev.desc.product,
        uac_version: if f.version == usb_audio::desc::UacVersion::Uac2 { 2 } else { 1 },
        name: id_name(b"usb-audio", dev.desc.vendor, dev.desc.product),
        ..UsbAudioDeviceInfo::default()
    };
    for alt in &f.alts {
        let (dir, channels, bits) = if alt.is_playback() {
            (USB_AUDIO_DIR_PLAYBACK, &mut info.playback_channels, &mut info.playback_bits)
        } else {
            (USB_AUDIO_DIR_CAPTURE, &mut info.capture_channels, &mut info.capture_bits)
        };
        info.dirs |= dir;
        *channels = (*channels).max(alt.channels);
        *bits = (*bits).max(alt.bit_resolution);
        for (i, &rate) in USB_AUDIO_RATES.iter().enumerate() {
            if alt.rates.supports(rate) {
                info.rates |= 1 << i;
            }
        }
    }
    info
}

pub fn midi_ports(id: u32, dev: &AttachedDevice<'_>, m: &MidiStreaming) -> Vec<UsbMidiPortInfo> {
    let cables = |dir_in: bool| m.endpoints.iter().filter(|e| e.ep.is_in() == dir_in).map(|e| e.jacks.len()).max().unwrap_or(0).min(16);
    let (ins, outs) = (cables(true), cables(false));
    (0..ins.max(outs))
        .map(|c| UsbMidiPortInfo {
            port_id: id << 4 | c as u32,
            dev_id: id,
            cable: c as u8,
            dirs: if c < ins { USB_MIDI_DIR_IN } else { 0 } | if c < outs { USB_MIDI_DIR_OUT } else { 0 },
            vendor: dev.desc.vendor,
            product: dev.desc.product,
            name: id_name(b"usb-midi", dev.desc.vendor, dev.desc.product),
            ..UsbMidiPortInfo::default()
        })
        .collect()
}

pub fn video_format(f: PixelFormat) -> u32 {
    match f {
        PixelFormat::Yuy2 => USB_VIDEO_FMT_YUY2,
        PixelFormat::Nv12 => USB_VIDEO_FMT_NV12,
        PixelFormat::Mjpeg => USB_VIDEO_FMT_MJPEG,
    }
}

pub fn video_info(id: u32, dev: &AttachedDevice<'_>, f: &VideoFunction) -> UsbVideoDeviceInfo {
    let first = f.frames.first();
    UsbVideoDeviceInfo {
        dev_id: id,
        vendor: dev.desc.vendor,
        product: dev.desc.product,
        uvc_version: f.uvc_bcd,
        frame_count: f.frames.len().min(usize::from(u16::MAX)) as u16,
        formats: f.frames.iter().fold(0, |m, fr| m | video_format(fr.format)),
        max_width: f.frames.iter().map(|fr| fr.width).max().unwrap_or(0),
        max_height: f.frames.iter().map(|fr| fr.height).max().unwrap_or(0),
        default_width: first.map_or(0, |fr| fr.width),
        default_height: first.map_or(0, |fr| fr.height),
        name: id_name(b"usb-video", dev.desc.vendor, dev.desc.product),
        ..UsbVideoDeviceInfo::default()
    }
}

/// The frame `cfg` asks for: its format (or the device's first), the nearest size by area
/// difference (or the format's first frame for 0x0).
pub fn pick_frame<'a>(f: &'a VideoFunction, cfg: &UsbVideoStreamCfg) -> Option<&'a FrameDesc> {
    let format = match cfg.format {
        0 => f.frames.first()?.format,
        want => f.frames.iter().map(|fr| fr.format).find(|&fmt| video_format(fmt) == want)?,
    };
    let frames = f.frames.iter().filter(|fr| fr.format == format);
    if cfg.width == 0 || cfg.height == 0 {
        return f.frames.iter().find(|fr| fr.format == format);
    }
    let want = i64::from(cfg.width) * i64::from(cfg.height);
    frames.min_by_key(|fr| (i64::from(fr.width) * i64::from(fr.height) - want).abs())
}

pub fn blk_info(id: u32, dev: &AttachedDevice<'_>, blocks: u64, write_protected: bool) -> UsbBlkDeviceInfo {
    UsbBlkDeviceInfo {
        dev_id: id,
        block_size: BLK_BLOCK as u32,
        blocks,
        vendor: dev.desc.vendor,
        product: dev.desc.product,
        flags: if write_protected { USB_BLK_WRITE_PROTECTED } else { 0 },
        name: id_name(b"usb-blk", dev.desc.vendor, dev.desc.product),
        ..UsbBlkDeviceInfo::default()
    }
}

pub fn serial_info(id: u32, index: u8, dev: &AttachedDevice<'_>) -> UsbSerialPortInfo {
    UsbSerialPortInfo {
        port_id: id << 4 | u32::from(index),
        dev_id: id,
        vendor: dev.desc.vendor,
        product: dev.desc.product,
        name: id_name(b"usb-serial", dev.desc.vendor, dev.desc.product),
        ..UsbSerialPortInfo::default()
    }
}

// --- samples as bits ------------------------------------------------------------------------------

/// An `f32` sample's bits as an S32-scale integer (`1.0` -> `i32::MAX`), saturating, NaN to 0.
/// Integer arithmetic only: the kernel has no floating point.
pub fn f32_bits_to_s32(bits: u32) -> i32 {
    let exp = (bits >> 23 & 0xFF) as i32;
    let neg = bits >> 31 != 0;
    let mag: u64 = match exp {
        0 => 0,
        0xFF if bits & 0x7F_FFFF != 0 => 0,
        0xFF => u64::MAX,
        _ => {
            // |x| = mant * 2^(exp - 150); scaled by 2^31: mant * 2^(exp - 119).
            let mant = u64::from(bits & 0x7F_FFFF | 0x80_0000);
            match exp - 119 {
                s if s >= 40 => u64::MAX,
                s if s >= 0 => mant << s,
                s if s > -25 => mant >> -s,
                _ => 0,
            }
        }
    };
    let mag = mag.min(i32::MAX as u64) as i32;
    if neg {
        -mag
    } else {
        mag
    }
}

/// An S32-scale integer as `f32` bits (`i32::MIN` -> `-1.0`), truncating to 24 bits of mantissa.
pub fn s32_to_f32_bits(v: i32) -> u32 {
    if v == 0 {
        return 0;
    }
    let sign = if v < 0 { 1u32 << 31 } else { 0 };
    let mag = v.unsigned_abs();
    let msb = 31 - mag.leading_zeros();
    let mant = if msb >= 23 { mag >> (msb - 23) } else { mag << (23 - msb) };
    sign | (msb + 96) << 23 | (mant & 0x7F_FFFF)
}
