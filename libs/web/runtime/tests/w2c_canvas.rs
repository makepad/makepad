#![forbid(unsafe_code)]

use makepad_web_dom::NodeId;
use makepad_web_gpu_core::HalGpuBackend;
use makepad_web_net::MockTransport;
use makepad_web_runtime::{PageSession, ResourceOp, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{CanvasHandle, FixedTextMeasurer, GpuBackend, GpuCanvasBacking, PageCommand, PageEvent, Size};
use std::num::NonZeroU32;
use std::sync::Arc;

fn open(backend: Arc<HalGpuBackend>) -> (PageSession, NodeId) {
    let config = RuntimeConfig { gpu_backend: Some(backend), ..RuntimeConfig::default() };
    let mut page = PageSession::with_transport(Size::new(1024., 1024.), config, MockTransport::default());
    page.handle_command(PageCommand::LoadHtml {
        base_url: "https://canvas.test/".into(),
        html: "<canvas id=c width=1024 height=1024></canvas>".into(),
    }, &mut FixedTextMeasurer);
    let node = page.dom().get_element_by_id(NodeId(NonZeroU32::MIN), "c").unwrap();
    (page, node)
}

fn eval(page: &mut PageSession, source: &str, expected: &str) -> Vec<RuntimeEvent> {
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    let value = events.iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
            assert!(*ok, "script error: {value}");
            Some(value.as_str())
        }
        _ => None,
    });
    assert_eq!(value, Some(expected));
    events
}

fn check_frame(events: Vec<RuntimeEvent>, node: NodeId, gpu: bool, pixel: (usize, usize, [u8; 4])) -> u64 {
    let handle = CanvasHandle(u64::from(node.0.get()));
    let mut frames = events.into_iter().filter_map(|event| match event {
        RuntimeEvent::Resource(ResourceOp::PutCanvasGpu { handle: h, surface }) if h == handle => {
            assert!(gpu);
            assert_eq!((surface.width, surface.height), (1024, 1024));
            assert!(matches!(surface.backing, GpuCanvasBacking::SharedNative { handle: 1.., .. }));
            let token = surface.lease_token().expect("a live broker lease");
            assert_eq!(token.frame_seq, surface.frame_id);
            Some(token.frame_seq)
        }
        RuntimeEvent::Resource(ResourceOp::PutCanvasRgba { handle: h, rgba, .. }) if h == handle => {
            assert!(!gpu, "native canvas lost its GPU texture");
            let at = (pixel.1 * 1024 + pixel.0) * 4;
            assert_eq!(rgba[at..at + 4], pixel.2);
            Some(0)
        }
        _ => None,
    });
    let sequence = frames.next().expect("canvas never reached presentation");
    assert!(frames.next().is_none());
    sequence
}

#[test]
fn w2c_gpu_canvas2d_dirty_rect_and_offscreen_worker() {
    let backend = Arc::new(HalGpuBackend::new());
    let native = backend.backend_name() != "hal-headless";
    let (mut page, node) = open(backend.clone());
    let red = eval(&mut page, "const ctx = document.getElementById('c').getContext('2d');
        ctx.fillStyle = '#ff0000'; ctx.fillRect(50, 64, 17, 7);
        Array.from(ctx.getImageData(52, 65, 1, 1).data).join()", "255,0,0,255");
    let first = check_frame(red, node, native, (52, 65, [255, 0, 0, 255]));
    let blue = eval(&mut page, "ctx.save(); ctx.beginPath(); ctx.rect(10, 12, 4, 3); ctx.clip();
        ctx.fillStyle = '#0000ff'; ctx.fillRect(0, 0, 100, 100); ctx.restore();
        [10, 11, 52].map(x => Array.from(ctx.getImageData(x, x === 52 ? 65 : 12, 1, 1).data).join()).join('|')",
        "0,0,255,255|0,0,255,255|255,0,0,255");
    let second = check_frame(blue, node, native, (10, 12, [0, 0, 255, 255]));
    if native {
        assert!(first > 0 && second > first);
        let stats = page.canvas_gpu_stats(node).expect("native uploads");
        assert_eq!(stats.commits, 2);
        assert_eq!(stats.uploaded_pixels, 17 * 7 + 4 * 3);
        assert_eq!(stats.last_upload, Some([10, 12, 4, 3]));
        assert_eq!(stats.full_uploads, 0);
    } else {
        assert!(page.canvas_gpu_stats(node).is_none());
    }
    drop(page);

    let (mut document, placeholder) = open(backend.clone());
    eval(&mut document, "const control = document.getElementById('c').transferControlToOffscreen(); control.width", "1024");
    let bridge = document.offscreen_placeholder_bridge(placeholder).unwrap();
    let worker_gpu = backend.clone();
    std::thread::spawn(move || {
        let (mut worker, canvas) = open(worker_gpu);
        eval(&mut worker, "const element = document.getElementById('c');
            const off = element.transferControlToOffscreen(); element.remove(); off.width", "1024");
        assert!(worker.bind_offscreen_placeholder(canvas, bridge));
        let events = eval(&mut worker, "const ctx = off.getContext('2d');
            ctx.putImageData(new ImageData(new Uint8ClampedArray([10,20,30,255]),1,1),700,404);
            Array.from(ctx.getImageData(700,404,1,1).data).join()", "10,20,30,255");
        assert!(!events.iter().any(|e| matches!(e, RuntimeEvent::Resource(
            ResourceOp::PutCanvasGpu { .. } | ResourceOp::PutCanvasRgba { .. }))));
        if native {
            let stats = worker.canvas_gpu_stats(canvas).unwrap();
            assert_eq!((stats.commits, stats.uploaded_pixels, stats.full_uploads), (1, 1, 0));
        }
    }).join().unwrap();
    let events = document.poll(&mut FixedTextMeasurer);
    let sequence = check_frame(events, placeholder, native, (700, 404, [10, 20, 30, 255]));
    assert_eq!(sequence > 0, native);
    assert!(!document.bind_offscreen_placeholder(placeholder, bridge), "a transfer capability is single-use");
    drop(document);
    let stats = backend.stats_snapshot();
    assert_eq!((stats.total_contexts, stats.total_vram_bytes), (0, 0), "worker left outstanding GPU resources");
}
