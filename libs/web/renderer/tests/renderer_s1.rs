#![forbid(unsafe_code)]
//! Renderer Slice 1: the wire codec, the resource store, the paint plan and the text measurer.

use makepad_web_types::{BorderData, BoxShadowData, FillGradientData, FillImageData, FormControlData, Plane3DData, SvgClipPathData, SvgFilterData, SvgMaskData, Transform3DData};
use makepad_web_renderer::domain_ipc::{
    decode_command, decode_event, encode_command, encode_event, IpcError, MAGIC, VERSION,
};
use makepad_web_renderer::image_store::{decode_image, parse_svg_document};
use makepad_web_renderer::makepad_widgets;
use makepad_web_renderer::painter::{item_bounds_in, plan_paint, Affine, PaintOp};
use makepad_web_renderer::text_measurer::choose_families;
use makepad_web_renderer::web_surface::{dom_code, dom_key};
use makepad_web_renderer::wt::{
    BorderRadii, BorderStyle, CanvasHandle, Color, CursorKind, DisplayItem, DisplayList, EdgeSizes,
    FontSpec, FormControlKind, GradientFill, GradientKind, GradientStop, ImageHandle, PageCommand, PageEvent, PermissionScope, PictureRef, Point, Rect,
    ScrollId, Size, SvgHandle, TextDecoration, TextMeasurer, Web3dApi, WebInputEvent,
};
use makepad_web_renderer::{DisplayListPainter, MakepadTextMeasurer, WebFonts, WebResourceStore, WebSurface};
use makepad_widgets::makepad_draw::cx_draw::CxDraw;
use makepad_widgets::test_cx::{checkout_test_cx, on_test_cx, PooledCx};
use makepad_widgets::*;
use std::rc::Rc;

fn register(vm: &mut ScriptVm) {
    makepad_widgets::script_mod(vm);
    makepad_web_renderer::script_mod(vm);
}

fn test_cx() -> PooledCx {
    checkout_test_cx(register)
}

fn command_frame(cmd: &PageCommand) -> Vec<u8> {
    let mut out = Vec::new();
    encode_command(cmd, &mut out);
    out
}

fn event_frame(evt: &PageEvent) -> Vec<u8> {
    let mut out = Vec::new();
    encode_event(evt, &mut out);
    out
}

fn every_input() -> Vec<WebInputEvent> {
    let key = |down: bool| {
        let (key, code) = ("\u{e9}".to_string(), "KeyE".to_string());
        if down {
            WebInputEvent::KeyDown { key, code, shift: true, ctrl: false, alt: true, meta: false }
        } else {
            WebInputEvent::KeyUp { key, code, shift: false, ctrl: true, alt: false, meta: true }
        }
    };
    vec![
        WebInputEvent::MouseMove { x: 1.5, y: -2.25 },
        WebInputEvent::MouseDown { x: 10.0, y: 20.0, button: 2, clicks: 3 },
        WebInputEvent::MouseUp { x: 10.0, y: 20.0, button: 1 },
        WebInputEvent::Wheel { x: 5.0, y: 6.0, dx: -0.0, dy: 120.5 },
        key(true),
        key(false),
        WebInputEvent::TextInput { text: "na\u{ef}ve \u{1f600}".to_string() },
        WebInputEvent::Resize { width: 1280.0, height: 720.0, dpi: 2.0 },
        WebInputEvent::MouseLeave,
        WebInputEvent::Copy,
        WebInputEvent::Cut,
        WebInputEvent::Paste { text: Some("p\u{e4}ste".to_string()), html: None, png: Some(vec![0x89, b'P', 0]) },
        WebInputEvent::CompositionStart,
        WebInputEvent::CompositionUpdate { text: "\u{306b}\u{307b}".to_string() },
        WebInputEvent::CompositionEnd { text: "\u{65e5}\u{672c}".to_string() },
    ]
}

/// Which variant, with no wildcard arm: a variant added to the contract fails to compile here
/// until the tests cover it.
fn input_variant(input: &WebInputEvent) -> usize {
    match input {
        WebInputEvent::MouseMove { .. } => 0,
        WebInputEvent::MouseDown { .. } => 1,
        WebInputEvent::MouseUp { .. } => 2,
        WebInputEvent::Wheel { .. } => 3,
        WebInputEvent::KeyDown { .. } => 4,
        WebInputEvent::KeyUp { .. } => 5,
        WebInputEvent::TextInput { .. } => 6,
        WebInputEvent::Resize { .. } => 7,
        WebInputEvent::MouseLeave => 8,
        WebInputEvent::Copy => 9,
        WebInputEvent::Cut => 10,
        WebInputEvent::Paste { .. } => 11,
        WebInputEvent::CompositionStart => 12,
        WebInputEvent::CompositionUpdate { .. } => 13,
        WebInputEvent::CompositionEnd { .. } => 14,
    }
}

fn command_variant(cmd: &PageCommand) -> usize {
    match cmd {
        PageCommand::Navigate { .. } => 0, PageCommand::LoadHtml { .. } => 1, PageCommand::Reload => 2,
        PageCommand::Back => 3, PageCommand::Forward => 4, PageCommand::Stop => 5,
        PageCommand::Input(_) => 6, PageCommand::EvalJs { .. } => 7, PageCommand::SetDarkMode(_) => 8,
        PageCommand::SetMuted(_) => 9, PageCommand::MediaPermissionDecision { .. } => 10, PageCommand::RevokeMediaCapture { .. } => 11,
        PageCommand::MediaDevicesChanged => 12,
    }
}

fn event_variant(evt: &PageEvent) -> usize {
    match evt {
        PageEvent::TitleChanged(_) => 0, PageEvent::UrlChanged(_) => 1, PageEvent::LoadingChanged(_) => 2,
        PageEvent::CursorChanged(_) => 3, PageEvent::Console { .. } => 4, PageEvent::EvalResult { .. } => 5,
        PageEvent::Frame(_) => 6, PageEvent::Crashed(_) => 7, PageEvent::Web3dBlocked { .. } => 8,
        PageEvent::Web3dActive { .. } => 9,
    }
}

fn item_variant(item: &DisplayItem) -> usize {
    match item {
        DisplayItem::PushClip { .. } => 0, DisplayItem::PopClip => 1, DisplayItem::PushOpacity(_) => 2, DisplayItem::PopOpacity => 3,
        DisplayItem::PushTransform(_) => 4, DisplayItem::PopTransform => 5, DisplayItem::PushScroll { .. } => 6, DisplayItem::PopScroll => 7,
        DisplayItem::FillRect { .. } => 8, DisplayItem::FillGradient(_) => 9, DisplayItem::BoxShadow(_) => 10, DisplayItem::Border(_) => 11,
        DisplayItem::TextRun { .. } => 12, DisplayItem::DrawImage { .. } => 13, DisplayItem::DrawSvg { .. } => 14, DisplayItem::DrawCanvas { .. } => 15,
        DisplayItem::EmbedSurface { .. } => 38, DisplayItem::SurfaceHitRegion { .. } => 39,
        DisplayItem::FormControl(_) => 16, DisplayItem::PushClipShape(_) => 17, DisplayItem::PushFilter(_) => 18, DisplayItem::PopFilter => 19,
        DisplayItem::BackdropFilter(_) => 20, DisplayItem::FillImage(_) => 21, DisplayItem::PushMask { .. } => 22, DisplayItem::MaskSource { .. } => 23,
        DisplayItem::PopMask => 24, DisplayItem::PushGroup { .. } => 25, DisplayItem::PopGroup => 26, DisplayItem::DrawVideo { .. } => 27,
        DisplayItem::PushSvgFilter(_) => 28, DisplayItem::PushSvgClipPath(_) => 29, DisplayItem::PushSvgMask(_) => 30, DisplayItem::PushTransform3D(_) => 31,
        DisplayItem::PopTransform3D => 32, DisplayItem::PushScene3D => 33, DisplayItem::BeginPlane3D(_) => 34, DisplayItem::EndPlane3D => 35,
        DisplayItem::PopScene3D => 36, DisplayItem::SetImageRendering { .. } => 37,
    }
}

fn covers(variants: impl Iterator<Item = usize>, count: usize) -> bool {
    let mut seen = vec![false; count];
    for variant in variants {
        seen[variant] = true;
    }
    seen.into_iter().all(|seen| seen)
}

#[test]
fn domain_ipc_command_roundtrip() {
    let mut commands = vec![
        PageCommand::Navigate { url: "https://example.org/a?b=c#d".to_string() },
        PageCommand::LoadHtml { base_url: "about:blank".to_string(), html: "<p>h\u{e9}llo</p>".to_string() },
        PageCommand::Reload,
        PageCommand::Back,
        PageCommand::Forward,
        PageCommand::Stop,
        PageCommand::EvalJs { id: u64::MAX, source: "1 + 1".to_string() },
        PageCommand::SetDarkMode(true),
        PageCommand::SetDarkMode(false), PageCommand::SetMuted(true), PageCommand::SetMuted(false),
        PageCommand::MediaPermissionDecision { request_id: 7, audio: PermissionScope::Denied, video: PermissionScope::AllowOnce },
        PageCommand::MediaPermissionDecision { request_id: u64::MAX, audio: PermissionScope::AllowOrigin, video: PermissionScope::Denied },
        PageCommand::RevokeMediaCapture { camera: true, mic: false }, PageCommand::MediaDevicesChanged,
        PageCommand::Navigate { url: String::new() },
    ];
    let inputs = every_input();
    assert!(covers(inputs.iter().map(input_variant), 15), "a WebInputEvent variant is not covered");
    commands.extend(inputs.into_iter().map(PageCommand::Input));
    assert!(covers(commands.iter().map(command_variant), 13), "a PageCommand variant is not covered");

    for cmd in &commands {
        let frame = command_frame(cmd);
        let decoded = decode_command(&frame).unwrap_or_else(|err| panic!("{cmd:?} did not decode: {err}"));
        assert_eq!(&decoded, cmd, "command changed on the wire");
        assert_eq!(command_frame(&decoded), frame, "re-encoding is not bit-equal for {cmd:?}");
        // Every proper prefix is a truncated frame.
        for len in 0..frame.len() {
            assert!(decode_command(&frame[..len]).is_err(), "{cmd:?} decoded from its first {len} bytes");
        }
        // No single corrupted byte panics, and one byte too many is refused.
        for at in 0..frame.len() {
            let mut bad = frame.clone();
            bad[at] ^= 0xff;
            let _ = decode_command(&bad);
        }
        let mut long = frame.clone();
        long.push(0);
        assert_eq!(decode_command(&long), Err(IpcError::TrailingBytes(1)));
    }

    // Floats travel as bits: NaN payloads, signed zero and infinities come back unchanged.
    let odd = PageCommand::Input(WebInputEvent::Wheel {
        x: f32::from_bits(0x7fc0_1234),
        y: -0.0,
        dx: f32::INFINITY,
        dy: f32::MIN_POSITIVE,
    });
    let frame = command_frame(&odd);
    assert_eq!(command_frame(&decode_command(&frame).unwrap()), frame, "float bits changed on the wire");

    // Each kind of corruption has its own error.
    let frame = command_frame(&PageCommand::Navigate { url: "abc".to_string() });
    assert_eq!(frame[..3], [MAGIC, VERSION, 0]);
    let with = |at: usize, byte: u8| {
        let mut bad = frame.clone();
        bad[at] = byte;
        decode_command(&bad)
    };
    assert_eq!(with(0, 0x00), Err(IpcError::BadMagic(0x00)));
    assert_eq!(with(1, VERSION + 1), Err(IpcError::UnsupportedVersion(VERSION + 1)));
    assert_eq!(with(2, 1), Err(IpcError::WrongKind { expected: 0, found: 1 }));
    assert_eq!(with(3, 200), Err(IpcError::InvalidTag { what: "PageCommand", tag: 200 }));
    assert_eq!(with(7, 0xff), Err(IpcError::LengthOverflow { what: "string", count: 0xff00_0003 }));
    assert_eq!(with(8, 0xff), Err(IpcError::InvalidUtf8));
    assert_eq!(decode_event(&frame), Err(IpcError::WrongKind { expected: 1, found: 0 }));
    let mut dark = command_frame(&PageCommand::SetDarkMode(true));
    *dark.last_mut().unwrap() = 2;
    assert_eq!(decode_command(&dark), Err(IpcError::InvalidBool(2)));
    let mut input = command_frame(&PageCommand::Input(WebInputEvent::MouseMove { x: 0.0, y: 0.0 }));
    input[4] = 99;
    assert_eq!(decode_command(&input), Err(IpcError::InvalidTag { what: "WebInputEvent", tag: 99 }));
    assert_eq!(decode_command(&[]), Err(IpcError::Truncated));

    // What the surface sends for keys is what a page expects to read.
    assert_eq!((dom_key(KeyCode::KeyA, false), dom_code(KeyCode::KeyA)), ("a".to_string(), "KeyA"));
    assert_eq!(dom_key(KeyCode::KeyA, true), "A");
    assert_eq!((dom_key(KeyCode::ReturnKey, false), dom_code(KeyCode::ReturnKey)), ("Enter".to_string(), "Enter"));
    assert_eq!((dom_key(KeyCode::ArrowLeft, false), dom_code(KeyCode::Key1)), ("ArrowLeft".to_string(), "Digit1"));
}

fn font(i: usize) -> FontSpec {
    FontSpec {
        families: FontSpec::families_from_strs(&["Helvetica Neue", "sans-serif"][..1 + i % 2]),
        size_px: 12.0 + (i % 5) as f32,
        weight: [400u16, 700, 300][i % 3],
        italic: i % 2 == 1,
        letter_spacing: (i % 3) as f32 * 0.5,
        word_spacing: (i % 4) as f32 - 1.0,
    }
}

fn control(i: usize) -> FormControlKind {
    match i % 6 {
        0 => FormControlKind::Button { label: format!("Send {i}"), pressed: i % 2 == 0 },
        1 => FormControlKind::TextInput {
            value: format!("v\u{e4}lue {i}"),
            placeholder: "Search".to_string(),
            password: i % 2 == 0,
            focused: i % 3 == 0,
            caret: i,
        },
        2 => FormControlKind::Checkbox { checked: i % 2 == 0 },
        3 => FormControlKind::Radio { checked: i % 2 == 1 },
        5 => FormControlKind::Range { value: (i % 100) as f32 / 100.0, focused: i % 2 == 0, active: i % 3 == 0 },
        _ => FormControlKind::Select { selected_label: format!("Option {i}") },
    }
}

/// Item `i` of a list that cycles through every variant, each with values of its own. A text
/// run keeps its text and font in `list`, which the item must then go into.
fn item(list: &mut DisplayList, i: usize) -> DisplayItem {
    let f = i as f32;
    let rect = Rect::new(f * 3.0, f * 2.0, 40.0 + f, 20.0 + f * 0.5);
    let radii = BorderRadii { tl: f % 7.0, tr: 1.0, br: 2.5, bl: 0.0 };
    let color = Color::rgba(i as u8, (i * 3) as u8, (i * 7) as u8, 255 - (i % 200) as u8);
    match i % 17 {
        0 => DisplayItem::PushClip { rect, radii },
        1 => DisplayItem::PopClip,
        2 => DisplayItem::PushOpacity(0.25 + (i % 3) as f32 * 0.25),
        3 => DisplayItem::PopOpacity,
        4 => DisplayItem::PushTransform([1.0, 0.0, 0.0, 1.0, f, -f]),
        5 => DisplayItem::PopTransform,
        6 => DisplayItem::PushScroll { id: ScrollId(i as u64), offset: Point::new(0.0, f) },
        7 => DisplayItem::PopScroll,
        8 => DisplayItem::FillRect { rect, color, radii },
        9 => DisplayItem::from(FillGradientData {
            rect,
            radii,
            tile: rect,
            pitch: Size::new(0.0, 0.0),
            fill: GradientFill {
                kind: GradientKind::Linear { angle_deg: f * 10.0 },
                stops: (0..2 + i % 5)
                    .map(|s| GradientStop { offset: s as f32 / 6.0, color: Color::rgb(s as u8 * 40, 0, 255) })
                    .collect(),
                repeating: false,
            },
        }),
        10 => DisplayItem::from(BoxShadowData {
            rect,
            offset: Point::new(2.0, 4.0),
            blur: 8.0,
            spread: -1.0,
            color,
            radii,
            inset: i % 2 == 0,
        }),
        11 => DisplayItem::from(BorderData {
            rect,
            widths: EdgeSizes { top: 1.0, right: 2.0, bottom: 3.0, left: 4.0 },
            colors: [color, Color::BLACK, Color::WHITE, Color::TRANSPARENT],
            styles: [BorderStyle::Solid, BorderStyle::Dashed, BorderStyle::Dotted, BorderStyle::Double],
            radii,
        }),
        12 => {
            let decoration = TextDecoration { underline: i % 2 == 0, line_through: i % 3 == 0, color, ..TextDecoration::default() };
            list.text_run(Point::new(f, f + 1.0), 200.0, &format!("run {i} caf\u{e9}"), &font(i), color, decoration)
        }
        13 => DisplayItem::DrawImage { rect, image: ImageHandle(i as u64) },
        14 => DisplayItem::DrawSvg { rect, svg: SvgHandle(u64::MAX - i as u64) },
        15 => DisplayItem::DrawCanvas { rect, canvas: CanvasHandle(i as u64 * 1000) },
        _ => DisplayItem::from(FormControlData { rect, kind: control(i), font_size: 13.0, disabled: i % 2 == 0, face: i % 3 != 0,
            accent: (i % 4 == 0).then_some(color), ink: color }),
    }
}

/// `list` with items `0..count` of [`item`] appended.
fn with_items(mut list: DisplayList, count: usize) -> DisplayList {
    for i in 0..count {
        let next = item(&mut list, i);
        list.push(next);
    }
    list
}

#[test]
fn fill_image_round_trips_the_wire() {
    let rect = Rect::new(1.0, 2.0, 8.0, 7.0);
    for picture in [PictureRef::Image(ImageHandle(u64::MAX)), PictureRef::Svg(SvgHandle(7))] {
        let event = PageEvent::Frame(page(vec![DisplayItem::from(FillImageData {
            rect, radii: BorderRadii::all(2.0), tile: Rect::new(-1.0, 0.0, 3.0, 4.0),
            pitch: Size::new(5.0, 0.0), picture,
        })]));
        let mut frame = event_frame(&event);
        assert_eq!(frame[1], VERSION);
        assert_eq!(decode_event(&frame).unwrap(), event);
        let kind_offset = frame.len() - 9;
        frame[kind_offset] = 2;
        assert_eq!(decode_event(&frame), Err(IpcError::InvalidTag { what: "PictureRef", tag: 2 }));
    }
}

#[test]
fn domain_ipc_display_list_roundtrip() {
    let list = with_items(DisplayList::new(Size::new(1024.0, 768.0), Size::new(1024.0, 9000.5), Color::rgb(250, 251, 252)), 200);
    assert_eq!(list.items.len(), 200);
    assert!(covers(list.items.iter().map(item_variant), 17), "a DisplayItem variant is not covered");
    // The two border styles the cycle above never reaches.
    let mut list = list;
    list.items.push(DisplayItem::from(BorderData {
        rect: Rect::ZERO,
        widths: EdgeSizes::ZERO,
        colors: [Color::BLACK; 4],
        styles: [BorderStyle::None, BorderStyle::Hidden, BorderStyle::Solid, BorderStyle::Solid],
        radii: BorderRadii::ZERO,
    }));
    // SVG references and 3D planes, each mask reading of `luminance`.
    let (svg, bbox) = (SvgHandle(u64::MAX - 1), Rect::new(1.0, 2.0, 3.0, 4.0));
    let matrix: [f32; 16] = std::array::from_fn(|i| i as f32 - 0.5);
    list.items.extend([
        DisplayItem::from(SvgFilterData { bounds: bbox, bbox, svg, filter: "blur(1px) url(#f)".into(), current_color: Color::BLACK }),
        DisplayItem::from(SvgClipPathData { bbox, svg, clip_id: "c".into() }),
        DisplayItem::from(SvgMaskData { bounds: bbox, bbox, svg, mask_id: "m".into(), luminance: None }),
        DisplayItem::from(SvgMaskData { bounds: bbox, bbox, svg, mask_id: "m".into(), luminance: Some(false) }),
        DisplayItem::from(Transform3DData { matrix, backface_hidden: true }),
        DisplayItem::PopTransform3D,
        DisplayItem::PushScene3D,
        DisplayItem::from(Plane3DData { matrix, bounds: bbox, backface_hidden: false }),
        DisplayItem::EndPlane3D,
        DisplayItem::PopScene3D,
        DisplayItem::SetImageRendering { pixelated: true },
        DisplayItem::SetImageRendering { pixelated: false },
        DisplayItem::SurfaceHitRegion { surface_id: makepad_web_renderer::wt::SurfaceId::LOCAL, rect: bbox, radii: BorderRadii::ZERO },
        DisplayItem::EmbedSurface { surface_id: makepad_web_renderer::wt::SurfaceId(u64::MAX), rect: bbox, clip_radii: BorderRadii::ZERO },
    ]);
    assert!((28..40).all(|v| list.items.iter().any(|i| item_variant(i) == v)), "an SVG, 3D or image-rendering item is not covered");

    let events = vec![
        PageEvent::TitleChanged("Example Domain".to_string()),
        PageEvent::UrlChanged("https://example.org/".to_string()),
        PageEvent::LoadingChanged(true),
        PageEvent::CursorChanged(CursorKind::Default),
        PageEvent::CursorChanged(CursorKind::Pointer),
        PageEvent::CursorChanged(CursorKind::Text),
        PageEvent::CursorChanged(CursorKind::NotAllowed),
        PageEvent::CursorChanged(CursorKind::Move),
        PageEvent::CursorChanged(CursorKind::Crosshair),
        PageEvent::Console { level: 3, message: "Uncaught TypeError".to_string() },
        PageEvent::EvalResult { id: 7, ok: false, value: "undefined".to_string() },
        PageEvent::Frame(DisplayList::default()),
        PageEvent::Frame(list.clone()),
        PageEvent::Crashed("out of memory".to_string()),
        PageEvent::Web3dBlocked { origin: "https://example.org".to_string(), api: Web3dApi::WebGl2 },
        PageEvent::Web3dActive { origin: "http://localhost:8080".to_string(), api: Web3dApi::WebGpu },
        PageEvent::Web3dActive { origin: "null".to_string(), api: Web3dApi::WebGl1 },
    ];
    assert!(covers(events.iter().map(event_variant), 10), "a PageEvent variant is not covered");
    for evt in &events {
        let frame = event_frame(evt);
        let decoded = decode_event(&frame).unwrap_or_else(|err| panic!("event did not decode: {err}"));
        assert_eq!(&decoded, evt, "event changed on the wire");
        assert_eq!(event_frame(&decoded), frame, "re-encoding an event is not bit-equal");
    }

    let frame = event_frame(&PageEvent::Frame(list.clone()));
    let PageEvent::Frame(decoded) = decode_event(&frame).unwrap() else { panic!("a frame decoded as another event") };
    assert_eq!(decoded, list, "the display list changed on the wire");
    assert_eq!(decoded.items.len(), 215);
    // A frame cut anywhere is refused, as is a command decoder handed an event.
    for len in (0..frame.len()).step_by(7) {
        assert!(decode_event(&frame[..len]).is_err(), "a list decoded from its first {len} bytes");
    }
    assert_eq!(decode_command(&frame), Err(IpcError::WrongKind { expected: 0, found: 1 }));
    // An item count the frame cannot hold is refused before room is reserved for it. The count
    // follows the geometry, the font table and the text arena: it ends the frame of the same
    // list with no items.
    let tables = event_frame(&PageEvent::Frame(DisplayList { items: Vec::new(), ..list.clone() }));
    assert_eq!(frame[..tables.len() - 4], tables[..tables.len() - 4], "the item count does not follow the tables");
    let count_at = tables.len() - 4;
    let mut huge = frame.clone();
    huge[count_at..count_at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(decode_event(&huge), Err(IpcError::LengthOverflow { what: "display items", count: u32::MAX as u64 }));
    let mut bad_item = frame.clone();
    bad_item[count_at + 4] = 255;
    assert_eq!(decode_event(&bad_item), Err(IpcError::InvalidTag { what: "DisplayItem", tag: 255 }));
    for at in (0..frame.len()).step_by(3) {
        let mut bad = frame.clone();
        bad[at] ^= 0xa5;
        let _ = decode_event(&bad);
    }
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for byte in bytes {
        crc ^= *byte as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & (!(crc & 1)).wrapping_add(1));
        }
    }
    !crc
}

fn png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

/// An 8-bit RGBA PNG whose pixel data is one stored (uncompressed) deflate block.
fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut header = Vec::new();
    header.extend_from_slice(&width.to_be_bytes());
    header.extend_from_slice(&height.to_be_bytes());
    header.extend_from_slice(&[8, 6, 0, 0, 0]);
    png_chunk(&mut out, b"IHDR", &header);
    let mut raw = Vec::new();
    for row in rgba.chunks(width as usize * 4) {
        raw.push(0);
        raw.extend_from_slice(row);
    }
    assert!(raw.len() <= u16::MAX as usize);
    let (mut a, mut b) = (1u32, 0u32);
    for byte in &raw {
        a = (a + *byte as u32) % 65521;
        b = (b + a) % 65521;
    }
    let mut zlib = vec![0x78, 0x01, 0x01];
    zlib.extend_from_slice(&(raw.len() as u16).to_le_bytes());
    zlib.extend_from_slice(&(!(raw.len() as u16)).to_le_bytes());
    zlib.extend_from_slice(&raw);
    zlib.extend_from_slice(&((b << 16) | a).to_be_bytes());
    png_chunk(&mut out, b"IDAT", &zlib);
    png_chunk(&mut out, b"IEND", &[]);
    out
}

const SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="48" height="24" viewBox="0 0 48 24"><rect x="4" y="4" width="40" height="16" rx="3" fill="#1a73e8"/><path d="M8 12 L20 12" stroke="#fff" stroke-width="2"/></svg>"##;

#[test]
fn resource_store_image_limits_and_decode() {
    let pixels: Vec<u8> = vec![
        255, 0, 0, 255, /**/ 0, 255, 0, 128, /**/ 0, 0, 255, 0, //
        1, 2, 3, 4, /**/ 250, 251, 252, 253, /**/ 9, 8, 7, 6,
    ];
    let png = encode_png(3, 2, &pixels);

    // Decoding and SVG parsing need no Cx.
    let image = decode_image(&png).expect("a valid PNG decodes");
    assert_eq!((image.width, image.height), (3, 2));
    assert_eq!(image.rgba, pixels, "decoded pixels are not the encoded ones");
    assert!(decode_image(&[]).is_err(), "empty data decoded");
    assert!(decode_image(b"not a picture at all").is_err(), "garbage decoded");
    assert!(decode_image(&png[..png.len() / 2]).is_err(), "half a PNG decoded");
    // The stored block's length no longer agrees with its complement: not a deflate stream.
    let mut corrupt = png.clone();
    let idat = corrupt.windows(4).position(|w| w == b"IDAT").unwrap();
    corrupt[idat + 4 + 3] ^= 0xff;
    assert!(decode_image(&corrupt).is_err(), "a PNG with a damaged pixel stream decoded");
    // A header that asks for more than the limits is refused for that, with no pixel data read.
    let mut oversized = encode_png(1, 1, &[0, 0, 0, 0]);
    let mut header = Vec::new();
    header.extend_from_slice(&9000u32.to_be_bytes());
    header.extend_from_slice(&9000u32.to_be_bytes());
    header.extend_from_slice(&[8, 6, 0, 0, 0]);
    let mut chunk = Vec::new();
    png_chunk(&mut chunk, b"IHDR", &header);
    oversized.splice(8..8 + chunk.len(), chunk);
    let err = decode_image(&oversized).expect_err("a 9000 x 9000 picture passed the 8192 limit");
    assert!(err.contains("TooLarge"), "the oversized picture failed for another reason: {err}");

    let doc = parse_svg_document(SVG).expect("a valid SVG parses");
    assert_eq!(doc.logical_size(), (48.0, 24.0));
    assert!(parse_svg_document("this is not svg").is_err(), "text without an <svg> element parsed");
    assert!(parse_svg_document("<html><body>no</body></html>").is_err(), "HTML parsed as SVG");
    assert!(parse_svg_document("<svg></svg>").is_err(), "an SVG with no content and no size parsed");
    assert!(
        parse_svg_document("<svg><defs><clipPath id=\"c\"><rect width=\"10\" height=\"10\"/></clipPath></defs></svg>").is_ok(),
        "a defs-only SVG document (such as DOC_DEFS) should parse cleanly"
    );
    assert!(parse_svg_document("<svg width=\"0\" height=\"10\"><rect/></svg>").is_err(), "a zero-wide SVG parsed");

    // The store, on a Cx with no window and no GPU.
    on_test_cx(move || {
        let mut cx = test_cx();
        let mut store = WebResourceStore::new();
        let id = ImageHandle(7);
        assert_eq!(store.put_encoded_image(&mut cx, id, &png), Ok((3, 2)));
        let first = store.image(id).expect("the image is stored").generation;
        // A failed put keeps the picture that was there; a good one replaces it.
        assert!(store.put_encoded_image(&mut cx, id, b"garbage").is_err());
        assert!(store.put_encoded_image(&mut cx, id, &oversized).is_err());
        assert_eq!(store.image(id).map(|image| image.generation), Some(first), "a failed put replaced the image");
        assert_eq!(store.put_encoded_image(&mut cx, id, &encode_png(1, 1, &[1, 2, 3, 4])), Ok((1, 1)));
        let second = store.image(id).unwrap();
        assert!(second.generation > first && (second.width, second.height) == (1, 1), "the image was not replaced");
        store.remove_image(id);
        assert!(store.image(id).is_none(), "a removed image is still stored");
        assert!(store.put_encoded_image(&mut cx, ImageHandle(8), &[]).is_err());
        assert!(store.image(ImageHandle(8)).is_none());

        let canvas = CanvasHandle(1);
        store.put_rgba(&mut cx, canvas, 3, 2, &pixels);
        let drawn = store.canvas(canvas).expect("the canvas is stored").clone();
        assert_eq!((drawn.width, drawn.height), (3, 2));
        // Pixels that do not fit the size, and a size past the limits, leave it as it was.
        store.put_rgba(&mut cx, canvas, 4, 4, &pixels);
        store.put_rgba(&mut cx, canvas, 9000, 1, &[0; 4]);
        store.put_rgba(&mut cx, canvas, 0, 0, &[]);
        assert_eq!(store.canvas(canvas).map(|c| (c.width, c.height, c.generation)), Some((3, 2, drawn.generation)));
        // Same size: the same texture takes the new pixels.
        store.put_rgba(&mut cx, canvas, 3, 2, &pixels);
        let redrawn = store.canvas(canvas).unwrap();
        assert!(redrawn.generation > drawn.generation, "new canvas pixels kept the old generation");
        assert_eq!(redrawn.texture.texture_id(), drawn.texture.texture_id(), "a same-size canvas got a new texture");

        let svg = SvgHandle(3);
        assert_eq!(store.put_svg(svg, SVG), Ok((48.0, 24.0)));
        assert!(store.put_svg(svg, "garbage").is_err());
        assert!(store.svg(svg).is_some_and(|svg| !svg.doc.root.is_empty()), "a failed put dropped the SVG");
        store.remove_svg(svg);
        store.remove_canvas(canvas);
        assert!(store.svg(svg).is_none() && store.canvas(canvas).is_none());
    });
}

fn fill(x: f32, y: f32, w: f32, h: f32) -> DisplayItem {
    DisplayItem::FillRect { rect: Rect::new(x, y, w, h), color: Color::rgb(10, 20, 30), radii: BorderRadii::ZERO }
}

fn page(items: Vec<DisplayItem>) -> DisplayList {
    DisplayList {
        viewport: Size::new(800.0, 600.0),
        content_size: Size::new(800.0, 6000.0),
        background: Color::WHITE,
        items,
        ..Default::default()
    }
}

/// The plan's clip ops nest and close: the invariant that keeps the Cx2d clip stack balanced.
fn clip_ops_balanced(ops: &[PaintOp]) -> bool {
    let mut depth = 0i32;
    let mut layers = Vec::new();
    for op in ops {
        match op {
            PaintOp::PushClip(_) => depth += 1,
            PaintOp::PopClip => depth -= 1,
            PaintOp::BeginLayer(id) => layers.push((*id, depth)),
            PaintOp::EndLayer(id) => {
                if layers.pop() != Some((*id, depth)) { return false; }
            }
            PaintOp::Backdrop { layer, .. } if layers.last().map(|(id, _)| id) != Some(layer) => return false,
            _ => {}
        }
        if depth < layers.last().map_or(0, |(_, outer)| *outer) {
            return false;
        }
    }
    depth == 0 && layers.is_empty()
}

#[test]
fn painter_clip_stack_and_bounds_culling() {
    // Pops with nothing open are ignored, in every kind, at any point of the list.
    let list = page(vec![
        DisplayItem::PopClip,
        DisplayItem::PopOpacity,
        DisplayItem::PopTransform,
        DisplayItem::PopScroll,
        fill(10.0, 10.0, 50.0, 50.0),
        DisplayItem::PopClip,
        DisplayItem::PopClip,
        fill(20.0, 20.0, 50.0, 50.0),
    ]);
    let plan = plan_paint(&list);
    assert_eq!(plan.stats.unbalanced_pops, 6, "pops with no push open were not all ignored");
    assert_eq!((plan.stats.items, plan.stats.drawn, plan.stats.culled), (2, 2, 0));
    assert!(plan.ops.iter().all(|op| matches!(op, PaintOp::Draw(_))), "an unbalanced pop reached the plan");

    // Culling against the viewport and against clips.
    let list = page(vec![
        fill(10.0, 10.0, 50.0, 50.0),                     // drawn
        fill(10.0, 5000.0, 50.0, 50.0),                   // below the viewport
        fill(-200.0, 10.0, 50.0, 50.0),                   // left of it
        fill(790.0, 590.0, 50.0, 50.0),                   // drawn: overlaps the corner
        fill(800.0, 10.0, 50.0, 50.0),                    // touches the edge only
        fill(10.0, 10.0, 0.0, 50.0),                      // empty
        fill(10.0, 10.0, f32::NAN, 50.0),                 // not a rectangle
        DisplayItem::PushClip { rect: Rect::new(100.0, 100.0, 100.0, 100.0), radii: BorderRadii::all(8.0) },
        fill(120.0, 120.0, 10.0, 10.0),                   // drawn, under the rounded clip
        fill(300.0, 300.0, 10.0, 10.0),                   // in the viewport, outside the clip
        DisplayItem::PushClip { rect: Rect::new(150.0, 150.0, 500.0, 500.0), radii: BorderRadii::ZERO },
        fill(190.0, 190.0, 100.0, 100.0),                 // drawn: reaches into both clips
        fill(210.0, 210.0, 100.0, 100.0),                 // inside the inner clip, outside the outer
        DisplayItem::PopClip,
        DisplayItem::PopClip,
        DisplayItem::PushClip { rect: Rect::new(900.0, 900.0, 10.0, 10.0), radii: BorderRadii::ZERO },
        fill(10.0, 10.0, 50.0, 50.0),                     // under a clip that is off the viewport
        DisplayItem::PopClip,
        fill(300.0, 300.0, 10.0, 10.0),                   // drawn: the clips are closed again
    ]);
    let plan = plan_paint(&list);
    assert_eq!((plan.stats.items, plan.stats.drawn, plan.stats.culled), (13, 5, 8), "wrong items were culled");
    assert_eq!(plan.stats.unbalanced_pops, 0);
    assert_eq!((plan.stats.clips_pushed, plan.stats.max_clip_depth), (2, 2), "the off-viewport clip made a clip op");
    assert!(clip_ops_balanced(&plan.ops), "the plan's clip ops do not close");
    let clips: Vec<Rect> = plan.ops.iter().filter_map(|op| if let PaintOp::PushClip(r) = op { Some(*r) } else { None }).collect();
    assert_eq!(clips, [Rect::new(100.0, 100.0, 100.0, 100.0), Rect::new(150.0, 150.0, 50.0, 50.0)], "a nested clip is not the intersection");
    let draws: Vec<_> = plan.ops.iter().filter_map(|op| if let PaintOp::Draw(d) = op { Some(d) } else { None }).collect();
    assert!(draws[0].rounded_clip.is_none() && draws[4].rounded_clip.is_none(), "a draw outside every clip has a rounded clip");
    assert_eq!(draws[2].rounded_clip.map(|clip| clip.radii), Some(BorderRadii::all(8.0)), "the rounded clip did not reach its content");
    assert_eq!(draws[3].rounded_clip.map(|clip| clip.rect), Some(Rect::new(100.0, 100.0, 100.0, 100.0)), "a square clip dropped the rounded one around it");

    // Scroll, transform and opacity decide what is visible; pushes left open are closed.
    let far = fill(10.0, 5000.0, 50.0, 50.0);
    let list = page(vec![
        far.clone(),                                                               // culled
        DisplayItem::PushScroll { id: ScrollId(1), offset: Point::new(0.0, 4900.0) },
        far.clone(),                                                               // drawn at y = 100
        fill(10.0, 10.0, 50.0, 50.0),                                              // scrolled off the top
        DisplayItem::PopScroll,
        DisplayItem::PushTransform([2.0, 0.0, 0.0, 2.0, 0.0, 0.0]),
        fill(390.0, 10.0, 20.0, 20.0),                                             // drawn at x = 780
        fill(410.0, 10.0, 20.0, 20.0),                                             // scaled out of the viewport
        DisplayItem::PopTransform,
        DisplayItem::PushOpacity(0.5),
        DisplayItem::PushOpacity(0.5),
        fill(10.0, 10.0, 50.0, 50.0),                                              // drawn at a quarter
        DisplayItem::PushOpacity(0.0),
        fill(10.0, 10.0, 50.0, 50.0),                                              // invisible
        DisplayItem::PopOpacity,
        DisplayItem::PushTransform([0.0, 1.0, -1.0, 0.0, 100.0, 0.0]),
        fill(10.0, 10.0, 50.0, 50.0),                                              // drawn, turned a quarter
        DisplayItem::PushClip { rect: Rect::new(0.0, 0.0, 60.0, 60.0), radii: BorderRadii::all(4.0) },
        fill(10.0, 10.0, 50.0, 50.0),                                              // drawn
        // The opacity pop skips the open clip and transform, closing them; the rest stays open.
        DisplayItem::PopOpacity,
        fill(10.0, 10.0, 50.0, 50.0),                                              // drawn at a half, unturned
        DisplayItem::PushClip { rect: Rect::new(0.0, 0.0, 400.0, 400.0), radii: BorderRadii::ZERO },
    ]);
    let plan = plan_paint(&list);
    assert_eq!((plan.stats.items, plan.stats.drawn, plan.stats.culled), (10, 6, 4), "state did not decide visibility");
    assert_eq!(plan.stats.unbalanced_pops, 0);
    assert_eq!(plan.stats.unclosed_pushes, 4, "pushes left open were not counted");
    assert_eq!(plan.stats.approximated_transforms, 0);
    assert!(clip_ops_balanced(&plan.ops), "a clip left open in the list is open in the plan");
    let draws: Vec<_> = plan.ops.iter().filter_map(|op| if let PaintOp::Draw(d) = op { Some(d) } else { None }).collect();
    assert_eq!(draws[0].transform.map_point(Point::new(10.0, 5000.0)), Point::new(10.0, 100.0), "scroll offset is not subtracted");
    assert_eq!(draws[1].transform.map_bounds(Rect::new(390.0, 10.0, 20.0, 20.0)), Rect::new(780.0, 20.0, 40.0, 40.0));
    assert_eq!(draws[2].opacity, 1.0, "the inner group applies its opacity at composite time");
    assert_eq!((plan.stats.layers, plan.stats.approximated_clips), (3, 0), "the turned clip cuts in a layer of its own");
    assert_eq!(draws[3].transform.map_point(Point::new(10.0, 0.0)), Point::new(100.0, 10.0));
    assert!(draws[4].rounded_clip.is_none(), "a turned clip cuts its layer, not each draw in it");
    assert_eq!((draws[5].opacity, draws[5].transform.is_axis_aligned()), (1.0, true), "the inner pop must return to the outer layer");

    // A list with no viewport is planned unculled; text gets generous bounds.
    let mut unbounded = page(vec![fill(10.0, 5000.0, 50.0, 50.0)]);
    unbounded.viewport = Size::ZERO;
    assert_eq!(plan_paint(&unbounded).stats.drawn, 1);
    let mut texts = DisplayList::default();
    let run = texts.text_run(Point::new(100.0, 200.0), 0.0, "hello", &FontSpec::default(), Color::BLACK, TextDecoration::default());
    let bounds = item_bounds_in(&texts, &run).unwrap();
    assert!(bounds.x < 100.0 && bounds.y < 200.0 && bounds.right() >= 180.0 && bounds.bottom() >= 232.0);
    assert!(item_bounds_in(&texts, &DisplayItem::PopClip).is_none());

    // The same lists through the real painter and the widget: nothing panics, the shaders
    // compile, and the Cx2d clip stack is left as it was found.
    let planned = plan.stats;
    on_test_cx(move || {
        let mut cx = test_cx();
        let (mut painter, mut surface) = cx.with_vm(|vm| {
            (DisplayListPainter::script_new_with_default(vm), WebSurface::script_new_with_default(vm))
        });
        let mut store = WebResourceStore::new();
        store.put_encoded_image(&mut cx, ImageHandle(13), &encode_png(1, 1, &[255, 0, 0, 255])).unwrap();
        store.put_rgba(&mut cx, CanvasHandle(15000), 1, 1, &[0, 255, 0, 255]);
        store.put_svg(SvgHandle(u64::MAX - 14), SVG).unwrap();
        // Every variant with every kind of unbalanced pop, in the viewport.
        let mut everything = with_items(page(Vec::new()), 17 * 6);
        everything.items.extend([DisplayItem::PopClip, DisplayItem::PopTransform, DisplayItem::PopScroll, DisplayItem::PopOpacity]);
        let expected = plan_paint(&everything).stats;
        assert!(expected.drawn > 20 && expected.unbalanced_pops == 4);

        let size = dvec2(800.0, 600.0);
        let pass = DrawPass::new(&mut cx);
        pass.set_size(&mut cx, size);
        let mut draw_list = DrawList2d::new(&mut cx);
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(&mut cx, &event);
        let mut cx2d = Cx2d::new(&mut draw);
        cx2d.begin_pass(&pass, None);
        draw_list.begin_always(&mut cx2d);
        cx2d.begin_root_turtle(size, Layout::flow_down());
        painter.paint(&mut cx2d, dvec2(0.0, 0.0), &everything, &mut store);
        painter.paint(&mut cx2d, dvec2(40.0, 30.0), &list, &mut store);
        assert_eq!(painter.stats, planned, "the painter did not follow its plan");
        painter.paint(&mut cx2d, dvec2(0.0, 0.0), &everything, &mut store);
        assert_eq!(painter.stats, expected);
        assert_eq!(painter.missing_resources, 15, "draws of handles the store does not hold were not skipped");
        surface.set_display_list(&mut cx2d, Rc::new(everything.clone()));
        let _ = surface.draw_walk(&mut cx2d, &mut Scope::empty(), Walk::fixed(800.0, 600.0));
        assert_eq!(surface.paint_stats(), expected, "the surface did not paint its list");
        cx2d.end_pass_sized_turtle();
        draw_list.end(&mut cx2d);
        cx2d.end_pass(&pass);
        drop(cx2d);
        drop(draw);
        assert!(painter.draw_box.area().is_valid(&cx), "no box was submitted");
        // A shader that fails on a backend draws nothing there and says so nowhere on screen:
        // the box shader must come out of the compiler for each of them, with its own code in.
        let id = painter.draw_box.draw_vars.draw_shader_id.expect("the DrawWebBox shader did not compile");
        cx.with_vm(|vm| {
            let program = vm.cx().draw_shaders[id.index].mapping.source.as_object();
            for backend in ["metal", "hlsl", "glsl", "wgsl"] {
                let result = script_eval!(vm, {mod.shader.test_compile_draw_source(#(program), #(backend), false)});
                let source = vm.heap().string_with(result, |_, text| text.to_string()).expect("shader source");
                assert!(!source.starts_with("ERRORS:") && source.contains("rrect"), "DrawWebBox on {backend}: {source}");
                assert!(source.contains("wavy_coverage") && source.contains("sin("), "missing wavy sine on {backend}");
            }
            assert!(vm.take_errors().is_empty(), "the box shader left script errors");
        });
    });
}

#[test]
fn rotated_and_skewed_affine_plan_and_range_control() {
    let (sin, cos) = std::f32::consts::FRAC_PI_4.sin_cos();
    let turn = [cos, sin, -sin, cos, 120.0, 40.0];
    let skew = [1.0, 0.0, 30f32.to_radians().tan(), 1.0, 0.0, 0.0];
    let transform = Affine::from_array(turn).then_inner(&Affine::from_array(skew));
    let rect = Rect::new(0.0, 0.0, 32.0, 16.0);
    let mut list = page(Vec::new());
    let run = list.text_run(Point::new(0.0, 0.0), 32.0, "V", &FontSpec::default(), Color::BLACK, TextDecoration::default());
    list.items = vec![
        DisplayItem::PushTransform(turn), DisplayItem::PushTransform(skew),
        DisplayItem::DrawCanvas { rect, canvas: CanvasHandle(1) },
        DisplayItem::DrawImage { rect, image: ImageHandle(2) },
        DisplayItem::DrawSvg { rect, svg: SvgHandle(3) },
        run,
        DisplayItem::from(FormControlData { rect, kind: FormControlKind::Range { value: 0.75, focused: true, active: true },
            font_size: 12.0, disabled: false, face: true, accent: None, ink: Color::BLACK }),
        DisplayItem::PushTransform([1.0, 2.0, 2.0, 4.0, 0.0, 0.0]),
        fill(0.0, 0.0, 10.0, 10.0),
        DisplayItem::PopTransform, DisplayItem::PopTransform, DisplayItem::PopTransform,
    ];
    let event = PageEvent::Frame(list.clone());
    assert_eq!(decode_event(&event_frame(&event)).unwrap(), event);
    let plan = plan_paint(&list);
    assert_eq!((plan.stats.drawn, plan.stats.culled, plan.stats.approximated_transforms), (5, 1, 0),
        "a singular transform with a nonempty AABB must still cull its draw");
    let corner = Point::new(rect.right(), rect.bottom());
    let mapped = transform.map_point(corner);
    let back = transform.invert().unwrap().map_point(mapped);
    assert!((back.x - corner.x).abs() < 0.0001 && (back.y - corner.y).abs() < 0.0001);
    let zero = page(vec![DisplayItem::PushTransform([0.0; 6]), fill(0.0,0.0,16.0,16.0), DisplayItem::PopTransform]);
    assert_eq!(plan_paint(&zero).stats.drawn, 0);

    on_test_cx(move || {
        let mut cx = test_cx();
        let mut painter = cx.with_vm(DisplayListPainter::script_new_with_default);
        let mut store = WebResourceStore::new();
        store.put_rgba(&mut cx, CanvasHandle(1), 1, 1, &[0,255,0,255]);
        store.put_image_rgba(&mut cx, ImageHandle(2), 1, 1, &[255,0,0,255]).unwrap();
        store.put_svg(SvgHandle(3), SVG).unwrap();
        let pass = DrawPass::new(&mut cx);
        let size = dvec2(320.0, 200.0);
        pass.set_size(&mut cx, size);
        let mut draw_list = DrawList2d::new(&mut cx);
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(&mut cx, &event);
        let mut drawing = Cx2d::new(&mut draw);
        drawing.begin_pass(&pass, None);
        draw_list.begin_always(&mut drawing);
        drawing.begin_root_turtle(size, Layout::flow_down());
        painter.paint(&mut drawing, dvec2(12.0, 8.0), &list, &mut store);
        drawing.end_pass_sized_turtle();
        draw_list.end(&mut drawing);
        drawing.end_pass(&pass);
        drop(drawing);
        drop(draw);
        assert_eq!(painter.missing_resources, 0);
        assert_eq!(painter.draw_box.xf_abcd, vec4(transform.a, transform.b, transform.c, transform.d));
        assert_eq!(painter.draw_box.xf_txty_aa.x, transform.tx + 12.0);
        assert_eq!(painter.draw_image.xf_abcd, painter.draw_box.xf_abcd);
        assert_eq!(painter.draw_text.xf_anchor, vec2(transform.tx + 12.0, transform.ty + 8.0));
        let mut svg = cx.with_vm(makepad_web_renderer::draw_web_box::DrawWebSvg::script_new_with_default);
        let matrix = painter.draw_box.xf_abcd;
        svg.set_transform(&cx, matrix, vec2(12.0, 8.0));
        // DrawSvg updates its first six lanes for each mesh. The web transform must survive it.
        for (uniform, expected) in [(id!(svg_xf_abcd), &[matrix.x, matrix.y, matrix.z, matrix.w][..]),
                (id!(svg_xf_txty), &[12.0, 8.0][..])] {
            let (offset, slots) = svg.draw_vars.uniform_range(&cx, uniform).expect("reflected SVG transform");
            assert!(offset >= 6, "SVG transform overlaps DrawSvg scale, offset, time or rotation");
            assert_eq!(slots, expected.len());
            assert_eq!(&svg.draw_vars.dyn_uniforms[offset..offset + slots], expected);
        }
        painter.draw_blend.draw_vars.ensure_compiled(&mut cx);
        for (name, shader) in [("box", painter.draw_box.draw_vars.draw_shader_id),
                ("blend", painter.draw_blend.draw_vars.draw_shader_id),
                ("texture", painter.draw_image.draw_vars.draw_shader_id), ("text", painter.draw_text.draw_vars.draw_shader_id),
                ("svg", svg.draw_vars.draw_shader_id)] {
            let id = shader.unwrap_or_else(|| panic!("missing {name} shader"));
            cx.with_vm(|vm| {
                let program = vm.cx().draw_shaders[id.index].mapping.source.as_object();
                for backend in ["metal", "hlsl", "glsl", "wgsl"] {
                    let source = script_eval!(vm, {mod.shader.test_compile_draw_source(#(program), #(backend), false)});
                    let source = vm.heap().string_with(source, |_, s| s.to_string()).expect("shader source");
                    assert!(!source.starts_with("ERRORS:"), "{name} on {backend}: {source}");
                }
            });
        }
    });
}

#[test]
fn text_measurer_units_signs_and_families() {
    // Reading a CSS family list needs no Cx.
    let families = |list: &[&str]| choose_families(&list.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    assert_eq!(families(&["sans-serif"]).names.len(), 0);
    assert!(families(&["Menlo", "monospace"]).mono && families(&["Menlo", "monospace"]).names == ["Menlo"]);
    assert_eq!(families(&["'Segoe UI'", "Roboto", "Arial", "Helvetica", "sans-serif"]).names, ["Segoe UI", "Roboto", "Arial", "Helvetica"]);
    assert_eq!(families(&["Georgia", "serif"]).names, ["Georgia", "Times New Roman", "Liberation Serif", "DejaVu Serif"]);
    let stack = ["A", "B", "C", "D", "E", "F", "G"];
    assert_eq!(families(&stack).names, stack, "a long stack keeps every family in order");
    assert_eq!(families(&["sans-serif", "Arial"]).names.len(), 0, "a family after the generic one was read");

    on_test_cx(|| {
        let mut cx = test_cx();
        let mut fonts = WebFonts::new(&mut cx);
        let spec = |size_px: f32| FontSpec { size_px, ..FontSpec::default() };
        // CSS px to points: 16 px is 12 pt.
        assert_eq!(fonts.style_for(&mut cx, &spec(16.0)).font_size, 12.0);
        let mut measurer = MakepadTextMeasurer::new(&mut cx, &mut fonts);
        let metrics = measurer.font_metrics(&spec(16.0));
        // The layouter's descender is negative; the contract's descent is positive.
        assert!(metrics.ascent > 8.0 && metrics.ascent < 20.0, "ascent {} is not that of a 16 px font", metrics.ascent);
        assert!(metrics.descent > 1.0 && metrics.descent < 8.0, "descent {} is not a positive depth", metrics.descent);
        assert!(metrics.line_height >= metrics.ascent + metrics.descent);
        let narrow = measurer.measure_width(&spec(16.0), "hello");
        let wide = measurer.measure_width(&spec(32.0), "hello");
        assert!(narrow > 16.0 && narrow < 80.0, "\"hello\" at 16 px measures {narrow}");
        assert!((wide - narrow * 2.0).abs() < 0.5, "width does not scale with the size: {narrow} and {wide}");
        assert_eq!(measurer.measure_width(&spec(16.0), ""), 0.0);
        // A trailing space has width: inline layout measures words with their spaces.
        assert!(measurer.measure_width(&spec(16.0), "hello ") > narrow);
        let bold = FontSpec { weight: 700, ..spec(16.0) };
        let mono = FontSpec { families: FontSpec::families_from_strs(&["monospace"]), ..spec(16.0) };
        assert!(measurer.measure_width(&bold, "hello") > narrow, "bold is not wider than regular");
        let (i, m) = (measurer.measure_width(&mono, "iiii"), measurer.measure_width(&mono, "mmmm"));
        assert!(i > 0.0 && (i - m).abs() < 0.01, "monospace is not fixed-pitch: {i} and {m}");
        // A named family that is not installed measures with the bundled face behind it.
        let named = FontSpec { families: FontSpec::families_from_strs(&["No Such Family 7f3a", "sans-serif"]), ..spec(16.0) };
        assert!((measurer.measure_width(&named, "hello") - narrow).abs() < 0.01, "an unknown family did not fall back");
    });
}

/// No transform turns text into outlines on a GPU that prefers SDF text.
#[test]
fn transformed_text_stays_on_the_atlas_where_sdf_text_is_preferred() {
    use makepad_widgets::makepad_platform::makepad_hal::{backend_id, info_flags, HalInfo};
    let (sin, cos) = 10f32.to_radians().sin_cos();
    let mut list = page(Vec::new());
    list.push(DisplayItem::PushTransform([12.0 * cos, 12.0 * sin, -12.0 * sin, 12.0 * cos, 20.0, 30.0]));
    list.push_text_run(Point::new(0.0, 0.0), 100.0, "Atlas", &FontSpec::default(), Color::BLACK, TextDecoration::default());
    list.push(DisplayItem::PopTransform);
    on_test_cx(move || {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.hal_attach_session(HalInfo { backend: backend_id::MALI, flags: info_flags::PREFER_SDF_TEXT, ..Default::default() });
        cx.init_cx_os();
        cx.with_vm(register);
        let mut painter = cx.with_vm(DisplayListPainter::script_new_with_default);
        let mut store = WebResourceStore::new();
        let pass = DrawPass::new(&mut cx);
        let size = dvec2(320.0, 200.0);
        pass.set_size(&mut cx, size);
        let mut draw_list = DrawList2d::new(&mut cx);
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(&mut cx, &event);
        let mut drawing = Cx2d::new(&mut draw);
        drawing.begin_pass(&pass, None);
        draw_list.begin_always(&mut drawing);
        drawing.begin_root_turtle(size, Layout::flow_down());
        painter.paint(&mut drawing, dvec2(0.0, 0.0), &list, &mut store);
        drawing.end_pass_sized_turtle();
        draw_list.end(&mut drawing);
        drawing.end_pass(&pass);
        assert_eq!(painter.stats.drawn, 1, "the text run was culled");
        assert!(!painter.draw_text.force_slug);
    });
}

#[test]
fn web_text_compiles_all_backends_and_carries_slug_and_rounded_clip() {
    let rect = Rect::new(10.0, 20.0, 200.0, 60.0);
    let (sin, cos) = 10f32.to_radians().sin_cos();
    // The clip is pushed while the transform is still axis-aligned, so it keeps its radii.
    let mut list = page(Vec::new());
    list.push(DisplayItem::PushClip { rect, radii: BorderRadii::all(12.0) });
    list.push(DisplayItem::PushTransform([1.25 * cos, 1.25 * sin, -1.25 * sin, 1.25 * cos, 20.25, 30.5]));
    list.push_text_run(Point::new(0.0, 0.0), 100.0, "Slug", &FontSpec::default(), Color::BLACK, TextDecoration::default());
    list.push(DisplayItem::PopTransform);
    list.push(DisplayItem::PopClip);
    on_test_cx(move || {
        let mut cx = test_cx();
        let mut painter = cx.with_vm(DisplayListPainter::script_new_with_default);
        let mut store = WebResourceStore::new();
        let pass = DrawPass::new(&mut cx);
        let size = dvec2(320.0, 200.0);
        pass.set_size(&mut cx, size);
        let mut draw_list = DrawList2d::new(&mut cx);
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(&mut cx, &event);
        let mut drawing = Cx2d::new(&mut draw);
        drawing.begin_pass(&pass, None);
        draw_list.begin_always(&mut drawing);
        drawing.begin_root_turtle(size, Layout::flow_down());
        painter.paint(&mut drawing, dvec2(0.0, 0.0), &list, &mut store);
        drawing.end_pass_sized_turtle();
        draw_list.end(&mut drawing);
        drawing.end_pass(&pass);
        drop(drawing);
        drop(draw);
        assert_eq!(painter.stats.drawn, 1, "the text run was culled");
        assert!(painter.draw_text.force_slug, "web text must draw as GPU vector outlines");
        assert_eq!(painter.draw_text.xf_anchor, vec2(20.25, 30.5));
        assert_eq!(painter.draw_text.clip_rect, vec4(rect.x - 20.25, rect.y - 30.5, rect.width, rect.height), "run-relative rounded clip");
        assert_eq!(painter.draw_text.clip_radii, vec4(12.0, 12.0, 12.0, 12.0), "rounded clip radii");
        let id = painter.draw_text.draw_vars.draw_shader_id.expect("text shader");
        cx.with_vm(|vm| {
            let program = vm.cx().draw_shaders[id.index].mapping.source.as_object();
            for backend in ["metal", "hlsl", "glsl", "wgsl"] {
                let source = script_eval!(vm, {mod.shader.test_compile_draw_source(#(program), #(backend), false)});
                let source = vm.heap().string_with(source, |_, s| s.to_string()).expect("shader source");
                assert!(!source.starts_with("ERRORS:"), "text on {backend}: {source}");
                for name in ["sample_web_slug_pixel", "rounded_cover"] {
                    assert!(source.contains(name), "text on {backend} lacks {name}");
                }
                // Only `glyph_position` may use the pixel grid: it places the native coverage images.
                // Outlines and fields go where the page puts them.
                let mut coverage_only = false;
                for line in source.lines() {
                    if line.starts_with('}') { coverage_only = false; }
                    if line.contains("glyph_position(") && line.trim_end().ends_with('{') { coverage_only = true; }
                    assert!(coverage_only || !(line.contains("floor(") && line.contains("baseline_y")),
                        "text on {backend} snaps its baseline to a pixel: {line}");
                }
            }
            assert!(vm.take_errors().is_empty(), "the text shader left script errors");
        });
    });
}
