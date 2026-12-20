#![forbid(unsafe_code)]

use makepad_web_runtime::{
    site_wire::{codec::*, FrameMessage}, CommittedFrame, ResourceOp, SiteCommand, SiteError,
    SiteEvent, SiteReply, WireNode, WirePayload, WireValue,
};
use makepad_web_types as wt;
use std::sync::Arc;

#[test]
fn site_wire_v3_rejects_bad_version_flags_nesting_and_hostile_counts() {
    let command = encode_command(&SiteCommand::CloseTab { tab_id: 17 }).unwrap();
    assert_eq!(command[..4], [0x53, 3, 0, 0]);
    assert!(matches!(decode_command(&command), Ok(SiteCommand::CloseTab { tab_id: 17 })));
    for version in [1, 2, 4] {
        let mut bad = command.clone();
        bad[1] = version;
        assert!(matches!(decode_command(&bad), Err(SiteError::ProtocolMismatch { expected: 3, found }) if version == found));
    }
    let mut bad = command;
    bad[3] = 128;
    assert!(matches!(decode_command(&bad), Err(SiteError::InvalidMessage(_))));
    let reply = SiteReply::Error(SiteError::InvalidMessage("flag".into()));
    assert!(matches!(decode_reply(&encode_reply(&reply).unwrap()), Ok(SiteReply::Error(SiteError::InvalidMessage(s))) if s == "flag"));
    let bulk = BulkHeader { version: 1, backing_alloc: 9, byte_len: 4096, checksum_crc32c: 87 };
    let bytes = encode_bulk_header(&bulk).unwrap();
    assert_eq!(decode_bulk_header(&bytes).unwrap(), bulk);
    let handle = wt::ImageHandle(5);
    let put = |n: Option<usize>, len| ResourceOp::PutImageEncoded {
        handle, width: 1, height: 1, rgba: n.map(|n| Arc::new(vec![10; n])),
        encoded: Arc::new(vec![7; len]), max_dim: 100,
    };
    let token = wt::SurfaceLeaseToken {
        context_id: 1, process_incarnation: 2, frame_seq: 3, backing_alloc: 4,
        slot: wt::SurfaceSlotId { surface_id: wt::GpuSurfaceId(5), surface_incarnation: 6, slot_index: 0 },
    };
    let video = |lease_token| VideoFramePacket {
        frame: wt::media::VideoFrameSurface {
            frame_id: 3, pts_ns: 7, duration_ns: 8, width: 1, height: 1, orientation: Default::default(),
            color: wt::media::VideoColorSpace::BT709, layout: wt::media::VideoPixelLayout::CpuRgba8,
            backing: wt::media::VideoFrameBacking::CpuBytes(Arc::new(vec![2; 4])), lease: None,
        },
        lease_token,
    };
    for token in [Some(token), None] {
        let packet = video(token);
        let bytes = encode_video_frame(&packet).unwrap();
        assert_eq!(decode_video_frame(&bytes).unwrap(), packet);
        assert!(decode_bulk_header(&bytes).is_err());
    }
    let bad = video(Some(wt::SurfaceLeaseToken { process_incarnation: 0, ..token }));
    assert!(matches!(decode_video_frame(&encode_video_frame(&bad).unwrap()), Err(SiteError::InvalidMessage(_))));
    let canvas = |token| ResourceOp::PutCanvasGpu {
        handle: wt::CanvasHandle(7),
        surface: wt::GpuCanvasSurface {
            frame_id: 3, width: 1, height: 1, lease: Some(wt::GpuSurfaceLease::from_token(token)),
            backing: wt::GpuCanvasBacking::CpuRgba8 { pixels: Arc::new(vec![1; 4]), flip_y: false },
        },
    };
    let resources = |ops| encode_event(&SiteEvent::Resources { tab_id: 1, nav_epoch: 2, frame_rev: 3, ops }).unwrap();
    let ops = vec![put(Some(4), 5), put(None, 6), ResourceOp::RemoveImage { handle }, canvas(token)];
    let bytes = resources(ops.clone());
    let SiteEvent::Resources { ops: received, .. } = decode_event(&bytes).unwrap() else { panic!() };
    assert_eq!(received, ops);
    let ResourceOp::PutCanvasGpu { surface, .. } = &received[3] else { panic!() };
    assert_eq!(surface.lease_token(), Some(token));
    for malformed in [put(Some(3), 5), put(None, 0), canvas(wt::SurfaceLeaseToken { frame_seq: 0, ..token })] {
        assert!(matches!(decode_event(&resources(vec![malformed])), Err(SiteError::InvalidMessage(_))));
    }

    let message = |nodes| encode_event(&SiteEvent::FrameMessage { tab_id: 1, nav_epoch: 1, message: FrameMessage {
        child: None, target_origin: "*".into(),
        payload: WirePayload { root: WireValue::NodeRef(0), nodes, ports: vec![], stream_ports: 0 },
    }}).unwrap();
    for key in [None, Some(u64::MAX)] {
        let bytes = message(vec![WireNode::OffscreenCanvas { width: 7, height: 3, placeholder_bridge: key }]);
        let SiteEvent::FrameMessage { message, .. } = decode_event(&bytes).unwrap() else { panic!() };
        assert!(matches!(message.payload.nodes.as_slice(),
            [WireNode::OffscreenCanvas { width: 7, height: 3, placeholder_bridge }] if *placeholder_bridge == key));
    }
    let chain = |n| message((0..n).map(|i| WireNode::Set(vec![WireValue::NodeRef((i + 1) % n)])).collect());
    assert!(decode_event(&chain(64)).is_ok());
    assert!(matches!(decode_event(&chain(65)), Err(SiteError::InvalidMessage(_))));
    let amplified = message(vec![WireNode::Set(Vec::new()); MAX_WIRE_COLLECTIONS_PER_FRAME + 1]);
    assert!(matches!(decode_event(&amplified), Err(SiteError::InvalidMessage(s)) if s == "collection budget"));

    let surface_id = wt::SurfaceId(2);
    let rect = wt::Rect::new(0., 0., 3., 4.);
    let clip_radii = wt::BorderRadii::ZERO;
    let mut list = wt::DisplayList::default();
    list.push(wt::DisplayItem::EmbedSurface { surface_id, rect, clip_radii });
    let mut matrix = [0.; 16];
    for i in [0, 5, 10, 15] { matrix[i] = 1.; }
    let placement = wt::EmbeddedSurfacePlacement {
        surface_id, frame_id: 2, content_rect: rect, visible_clip_rect: rect, clip_radii,
        transform_to_parent: matrix, scroll_id: None, effective_opacity: 1., paint_order: 0, hit_test_exempt: false,
    };
    let frame = encode_event(&SiteEvent::Frame(CommittedFrame {
        doc_incarnation: 8, clip_rect: rect, embedded_surfaces: vec![placement],
        display_list: Arc::new(list), ..Default::default()
    })).unwrap();
    let SiteEvent::Frame(f) = decode_event(&frame).unwrap() else { panic!() };
    assert_eq!((f.doc_incarnation, f.clip_rect, f.embedded_surfaces), (8, rect, vec![placement]));
    for original in [bytes, frame] {
        for i in 0..original.len() {
            let mut mutated = original.clone();
            mutated[i] ^= 0xff;
            let _ = decode_event(&mutated);
        }
    }
}
