//! Declarative headset-local rendering negotiated by `codecs::SPLIT_XR`.
//! Poses are metres followed by an xyzw quaternion, hands are left then right.

use super::{In, Out};
use std::io;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum LocalAnchor {
    #[default]
    Room,
    Head,
    HandLeft,
    HandRight,
    ControllerLeft,
    ControllerRight,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LocalTipsState {
    pub enabled: bool,
    pub controllers: [bool; 2],
    pub touching: [bool; 2],
    pub color_idle: [f32; 4],
    pub color_touch: [f32; 4],
    /// Optional room poses. With no override the headset uses its live input.
    pub overrides: [Option<[f32; 7]>; 2],
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LocalShape {
    /// Sphere, capsule, ring, arc, cone, badge or disc, numbered as in XrShapeKind.
    pub kind: u8,
    pub center: [f32; 3],
    pub orientation: [f32; 4],
    /// The SDF's radius, half-length, sweep, half-extents or rounding parameters.
    pub params: [f32; 4],
    pub color: [f32; 4],
    pub outline: [f32; 4],
    pub outline_px: f32,
    pub flags: u32,
}

impl LocalShape {
    pub const GHOST_OCCLUDED: u32 = 1;
    pub const PULSE: u32 = 1 << 1;
    pub const ACTIVE: u32 = 1 << 2;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum LocalTone {
    #[default]
    Normal,
    Meta,
    Error,
    Warning,
    Info,
    Good,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum LocalCellKind {
    #[default]
    Readout,
    Heading,
    Button,
    Toggle(bool),
    /// A zero step means continuous.
    Slider { value: f32, min: f32, max: f32, step: f32 },
    Badge,
    Blank,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LocalUiCell {
    pub action_id: u32,
    pub label: String,
    pub tone: LocalTone,
    /// Positive for a fixed pixel width, negative for a flex weight, zero for one share.
    pub width: f32,
    pub kind: LocalCellKind,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LocalUiRow {
    /// Pixels, or zero to share the remaining space.
    pub height: f32,
    pub cells: Vec<LocalUiCell>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LocalQuadPanel {
    pub panel_id: u32,
    pub anchor: LocalAnchor,
    pub pose: [f32; 7],
    pub size_m: [f32; 2],
    pub pixel_size: [u32; 2],
    pub opacity: f32,
    pub flags: u32,
    pub pad: f32,
    pub list_gap: f32,
    pub font_size: f32,
    pub title: String,
    pub rows: Vec<LocalUiRow>,
}

impl LocalQuadPanel {
    pub const INTERACTIVE: u32 = 1;
    pub const WRIST_FACING: u32 = 1 << 1;
    pub const BILLBOARD: u32 = 1 << 2;
    pub const VISIBLE: u32 = 1 << 3;
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LocalOverlayFrame {
    pub seq: u64,
    pub omit_flags: u32,
    pub time_s: f64,
    pub tips: LocalTipsState,
    pub shapes: Vec<LocalShape>,
    pub panels: Vec<LocalQuadPanel>,
}

impl LocalOverlayFrame {
    pub const OMIT_TIPS: u32 = 1;
    pub const OMIT_SHAPES: u32 = 1 << 1;
    pub const OMIT_PANELS: u32 = 1 << 2;
    pub const OMIT_WRIST: u32 = 1 << 3;
    /// Ordered overlay deltas only. Reuse the last list instead of replacing it
    /// with the empty list on the wire. The first frame always supplies both.
    pub const KEEP_SHAPES: u32 = 1 << 30;
    pub const KEEP_PANELS: u32 = 1 << 31;
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LocalMeshInstance {
    pub instance_id: u64,
    pub mesh_id: u64,
    pub anchor: LocalAnchor,
    pub local_pose: [f32; 7],
    pub scale: [f32; 3],
    pub authoritative_room_pose: [f32; 7],
    pub tint: [f32; 4],
    pub rim_glow: [f32; 4],
    pub flags: u32,
}

impl LocalMeshInstance {
    pub const OCCLUDE_PC_DEPTH: u32 = 1;
    pub const OCCLUDE_ENV_DEPTH: u32 = 1 << 1;
    pub const GRAB_PREDICTED: u32 = 1 << 2;
    pub const XRAY_OCCLUDED: u32 = 1 << 3;
    pub const CAST_SHADOW: u32 = 1 << 4;
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LocalLightProbe {
    pub sh_l2: [[f32; 3]; 9],
    pub sun_dir: [f32; 3],
    pub sun_color: [f32; 3],
    pub ambient_floor: [f32; 3],
    pub exposure: f32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LocalUiEvent {
    pub panel_id: u32,
    pub action_id: u32,
    pub kind: u8,
    pub value: f32,
    pub hand: u8,
}

impl LocalUiEvent {
    pub const HOVER: u8 = 0;
    pub const PRESS: u8 = 1;
    pub const RELEASE: u8 = 2;
    pub const SLIDER: u8 = 3;
    pub const TOGGLE: u8 = 4;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SplitStats {
    pub local_gpu_us: u32,
    pub quad_count: u8,
    pub mesh_count: u16,
    pub shape_count: u16,
    pub flags: u32,
}

impl SplitStats {
    pub const SPACE_WARP_ACTIVE: u32 = 1;
    pub const SPLIT_ENABLED: u32 = 1 << 1;
    pub const REAL_DEPTH_ACTIVE: u32 = 1 << 2;
}

impl<'a> In<'a> {
    /// Allocate only for elements actually read from the bounded message.
    pub(super) fn sequence<T>(&mut self, read: impl Fn(&mut Self) -> io::Result<T>) -> io::Result<Vec<T>> {
        let n = self.u32()?;
        let mut values = Vec::new();
        for _ in 0..n {
            values.push(read(self)?);
        }
        Ok(values)
    }

    fn anchor(&mut self) -> io::Result<LocalAnchor> {
        use LocalAnchor::*;
        [Room, Head, HandLeft, HandRight, ControllerLeft, ControllerRight]
            .get(self.u8()? as usize).copied()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid local anchor"))
    }
}

impl LocalOverlayFrame {
    pub(super) fn write(&self, o: &mut Out) {
        o.u64(self.seq).u32(self.omit_flags).u64(self.time_s.to_bits());
        let t = &self.tips;
        let mut flags = t.enabled as u8;
        for i in 0..2 {
            flags |= (t.controllers[i] as u8) << (1 + i);
            flags |= (t.touching[i] as u8) << (3 + i);
            flags |= (t.overrides[i].is_some() as u8) << (5 + i);
        }
        o.u8(flags).f32s(&t.color_idle).f32s(&t.color_touch);
        for pose in t.overrides.iter().flatten() {
            o.f32s(pose);
        }
        o.u32(self.shapes.len() as u32);
        for s in &self.shapes {
            o.u8(s.kind).f32s(&s.center).f32s(&s.orientation).f32s(&s.params)
                .f32s(&s.color).f32s(&s.outline).f32(s.outline_px).u32(s.flags);
        }
        o.u32(self.panels.len() as u32);
        for p in &self.panels {
            o.u32(p.panel_id).u8(p.anchor as u8).f32s(&p.pose).f32s(&p.size_m)
                .u32(p.pixel_size[0]).u32(p.pixel_size[1]).f32(p.opacity).u32(p.flags)
                .f32(p.pad).f32(p.list_gap).f32(p.font_size).str(&p.title).u32(p.rows.len() as u32);
            for row in &p.rows {
                o.f32(row.height).u32(row.cells.len() as u32);
                for cell in &row.cells {
                    cell.write(o);
                }
            }
        }
    }

    pub(super) fn read(r: &mut In) -> io::Result<Self> {
        let (seq, omit_flags, time_s) = (r.u64()?, r.u32()?, f64::from_bits(r.u64()?));
        let flags = r.u8()?;
        let tips = LocalTipsState {
            enabled: flags & 1 != 0,
            controllers: [flags & 2 != 0, flags & 4 != 0],
            touching: [flags & 8 != 0, flags & 16 != 0],
            color_idle: r.f32n()?,
            color_touch: r.f32n()?,
            overrides: [
                if flags & 32 != 0 { Some(r.f32n()?) } else { None },
                if flags & 64 != 0 { Some(r.f32n()?) } else { None },
            ],
        };
        let shapes = r.sequence(|r| Ok(LocalShape {
            kind: r.u8()?, center: r.f32n()?, orientation: r.f32n()?, params: r.f32n()?,
            color: r.f32n()?, outline: r.f32n()?, outline_px: r.f32()?, flags: r.u32()?,
        }))?;
        let panels = r.sequence(|r| Ok(LocalQuadPanel {
            panel_id: r.u32()?, anchor: r.anchor()?, pose: r.f32n()?, size_m: r.f32n()?,
            pixel_size: [r.u32()?, r.u32()?], opacity: r.f32()?, flags: r.u32()?,
            pad: r.f32()?, list_gap: r.f32()?, font_size: r.f32()?, title: r.str()?,
            rows: r.sequence(|r| Ok(LocalUiRow { height: r.f32()?, cells: r.sequence(LocalUiCell::read)? }))?,
        }))?;
        Ok(Self { seq, omit_flags, time_s, tips, shapes, panels })
    }
}

impl LocalUiCell {
    fn write(&self, o: &mut Out) {
        use LocalCellKind::*;
        o.u32(self.action_id).str(&self.label).u8(self.tone as u8).f32(self.width);
        match self.kind {
            Readout => o.u8(0),
            Heading => o.u8(1),
            Button => o.u8(2),
            Toggle(on) => o.u8(3).u8(on as u8),
            Slider { value, min, max, step } => o.u8(4).f32(value).f32(min).f32(max).f32(step),
            Badge => o.u8(5),
            Blank => o.u8(6),
        };
    }

    fn read(r: &mut In) -> io::Result<Self> {
        use LocalCellKind::*;
        use LocalTone::*;
        let (action_id, label) = (r.u32()?, r.str()?);
        let tone = [Normal, Meta, Error, Warning, Info, Good].get(r.u8()? as usize).copied()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid local tone"))?;
        let width = r.f32()?;
        let kind = match r.u8()? {
            0 => Readout,
            1 => Heading,
            2 => Button,
            3 => Toggle(r.bool()?),
            4 => Slider { value: r.f32()?, min: r.f32()?, max: r.f32()?, step: r.f32()? },
            5 => Badge,
            6 => Blank,
            _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid local cell kind")),
        };
        Ok(Self { action_id, label, tone, width, kind })
    }
}

impl LocalMeshInstance {
    pub(super) fn write(&self, o: &mut Out) {
        o.u64(self.instance_id).u64(self.mesh_id).u8(self.anchor as u8)
            .f32s(&self.local_pose).f32s(&self.scale).f32s(&self.authoritative_room_pose)
            .f32s(&self.tint).f32s(&self.rim_glow).u32(self.flags);
    }

    pub(super) fn read(r: &mut In) -> io::Result<Self> {
        Ok(Self {
            instance_id: r.u64()?, mesh_id: r.u64()?, anchor: r.anchor()?,
            local_pose: r.f32n()?, scale: r.f32n()?, authoritative_room_pose: r.f32n()?,
            tint: r.f32n()?, rim_glow: r.f32n()?, flags: r.u32()?,
        })
    }
}

impl LocalLightProbe {
    pub(super) fn write(&self, o: &mut Out) {
        for rgb in &self.sh_l2 {
            o.f32s(rgb);
        }
        o.f32s(&self.sun_dir).f32s(&self.sun_color).f32s(&self.ambient_floor).f32(self.exposure);
    }

    pub(super) fn read(r: &mut In) -> io::Result<Self> {
        let mut sh_l2 = [[0.0; 3]; 9];
        for rgb in &mut sh_l2 {
            *rgb = r.f32n()?;
        }
        Ok(Self { sh_l2, sun_dir: r.f32n()?, sun_color: r.f32n()?, ambient_floor: r.f32n()?, exposure: r.f32()? })
    }
}

#[cfg(test)]
mod tests {
    use crate::{xr::*, Inbox};

    #[test]
    fn split_tags_are_additive_and_skip_unknown_messages() {
        assert_eq!(XR_VERSION, 9);
        assert_eq!([tag::HELLO, tag::POSE, tag::RECENTER, tag::WELCOME, tag::VIDEO, tag::STANDBY], [1, 2, 11, 100, 102, 116]);
        assert_eq!([codecs::SPLIT_XR, codecs::SPACE_WARP, codecs::MULTI_QUAD], [1 << 23, 1 << 24, 1 << 25]);
        assert_eq!([server_caps::SPLIT_XR, server_caps::SPACE_WARP], [8, 16]);
        let mut inbox = Inbox::default();
        inbox.feed(&[122, 2, 0, 0, 0, 77, 42]);
        let frame = XrServerMsg::Overlay(LocalOverlayFrame::default());
        inbox.feed(&frame.encode());
        let (ty, data) = inbox.next().unwrap().unwrap();
        assert!(is_unknown_message(&XrServerMsg::decode(ty, &data).unwrap_err()));
        let (ty, data) = inbox.next().unwrap().unwrap();
        assert_eq!(XrServerMsg::decode(ty, &data).unwrap(), frame);
        assert!(is_unknown_message(&XrClientMsg::decode(14, &[]).unwrap_err()));
        assert!(XrServerMsg::decode(tag::MESH_DROP, &u32::MAX.to_le_bytes()).is_err());
    }

    #[test]
    fn local_input_and_stats_round_trip() {
        let messages = [
            XrClientMsg::LocalUiEvent(LocalUiEvent { panel_id: 9, action_id: 42, kind: LocalUiEvent::SLIDER, value: -7.5, hand: 1 }),
            XrClientMsg::SplitStats(SplitStats {
                local_gpu_us: 5467, quad_count: 7, mesh_count: 297, shape_count: 523,
                flags: SplitStats::SPLIT_ENABLED | SplitStats::REAL_DEPTH_ACTIVE | SplitStats::SPACE_WARP_ACTIVE,
            }),
        ];
        for (msg, tag) in messages.into_iter().zip([12, 13]) {
            let bytes = msg.encode();
            assert_eq!(bytes[0], tag);
            let decoded = XrClientMsg::decode(tag, &bytes[5..]).unwrap();
            assert_eq!(decoded, msg);
            assert_eq!(decoded.encode(), bytes);
            assert_eq!(XrClientMsg::decode_standby(tag, &bytes[5..]).unwrap(), None);
            assert!(!is_unknown_message(&XrClientMsg::decode(tag, &bytes[5..bytes.len() - 1]).unwrap_err()));
        }
    }

    #[test]
    fn split_snapshots_and_mesh_messages_round_trip() {
        use LocalCellKind::*;
        let cells = [Heading, Readout, Button, Toggle(true), Slider { value: 0.3, min: -1.0, max: 2.0, step: 0.1 }, Badge, Blank]
            .into_iter().enumerate().map(|(i, kind)| LocalUiCell {
                action_id: 20 + i as u32, kind, label: format!("row {i}"), tone: LocalTone::Good, width: -2.0,
            }).collect();
        let pose = [0.125, -0.5, 1.0, 0.0, 0.0, 0.0, 1.0];
        let overlay = LocalOverlayFrame {
            seq: 4, time_s: 2.0 / 3.0, omit_flags: LocalOverlayFrame::OMIT_SHAPES | LocalOverlayFrame::OMIT_TIPS | LocalOverlayFrame::OMIT_PANELS,
            tips: LocalTipsState {
                enabled: true, controllers: [false, true], touching: [true, false],
                color_idle: [0.2; 4], color_touch: [1.0; 4], overrides: [None, Some(pose)],
            },
            shapes: vec![LocalShape {
                kind: 2, center: [1.0; 3], orientation: [0.0, 0.0, 0.0, 1.0], params: [0.1, 0.2, 0.0, 0.0],
                color: [0.3; 4], outline: [0.6; 4], outline_px: 1.5, flags: LocalShape::PULSE | LocalShape::GHOST_OCCLUDED,
            }],
            panels: vec![LocalQuadPanel {
                panel_id: 7, anchor: LocalAnchor::HandLeft, pose, size_m: [0.2, 0.1], pixel_size: [512, 256],
                opacity: 0.95, flags: LocalQuadPanel::VISIBLE | LocalQuadPanel::INTERACTIVE, pad: 12.0, list_gap: 4.0,
                font_size: 22.0, title: "Light ☀".into(), rows: vec![LocalUiRow { height: 48.0, cells }],
            }],
        };
        let instances = [
            LocalAnchor::Room, LocalAnchor::Head, LocalAnchor::HandLeft, LocalAnchor::HandRight,
            LocalAnchor::ControllerLeft, LocalAnchor::ControllerRight,
        ].into_iter().enumerate().map(|(i, anchor)| LocalMeshInstance {
            instance_id: i as u64, mesh_id: 12, anchor, local_pose: pose, scale: [0.9; 3],
            authoritative_room_pose: [1.0; 7], tint: [0.7; 4], rim_glow: [0.3; 4], flags: LocalMeshInstance::CAST_SHADOW,
        }).collect();
        let messages = [
            XrServerMsg::Overlay(overlay),
            XrServerMsg::MeshChunk { mesh_id: 12, part: 1, parts: 2, total_bytes: 6, data: vec![1, 2, 3] },
            XrServerMsg::MeshDrop { mesh_ids: vec![12, 42] },
            XrServerMsg::LocalInstances { seq: 73, instances },
            XrServerMsg::LightProbe(LocalLightProbe {
                sh_l2: [[0.4; 3]; 9], sun_dir: [0.0, 1.0, 0.0], sun_color: [1.0; 3], ambient_floor: [0.1; 3], exposure: 2.0,
            }),
        ];
        for (msg, tag) in messages.into_iter().zip(117..=121) {
            let bytes = msg.encode();
            let mut inbox = Inbox::default();
            inbox.feed(&bytes);
            let (ty, data) = inbox.next().unwrap().unwrap();
            assert_eq!(ty, tag);
            assert!(inbox.next().unwrap().is_none());
            let decoded = XrServerMsg::decode(ty, &data).unwrap();
            assert_eq!(decoded, msg);
            assert_eq!(decoded.encode(), bytes);
            assert!(!is_unknown_message(&XrServerMsg::decode(ty, &data[..data.len() - 1]).unwrap_err()));
        }
    }
}
