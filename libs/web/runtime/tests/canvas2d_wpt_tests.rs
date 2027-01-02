//! Canvas 2D behaviour the WPT `html/canvas` suite exercises.

use makepad_web_net::MockTransport;
use makepad_web_runtime::{PageSession, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};

/// `px(ctx, x, y)` is a pixel's `r,g,b,a`; `name(f)` the name of what `f` throws.
const PRELUDE: &str = "const make = (w = 20, h = 10) => { const c = document.createElement('canvas'); c.width = w; c.height = h;
    return c.getContext('2d'); };
    const px = (ctx, x, y) => ctx.getImageData(x, y, 1, 1).data.join(',');
    const name = f => { try { f(); return 'ok'; } catch (e) { return e.name; } };\n";

/// Loads `html` into a fresh page and returns what `source` evaluates to after the prelude.
fn eval_on(html: &str, source: &str) -> String {
    let mut page = PageSession::with_transport(Size::new(300., 200.), Default::default(), MockTransport::default());
    page.handle_command(PageCommand::LoadHtml { base_url: "https://canvas.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
    let source = format!("{PRELUDE}{source}");
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source }, &mut FixedTextMeasurer);
    events.into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => Some(if ok { value } else { format!("threw {value}") }),
        _ => None,
    }).expect("a result")
}
fn eval(source: &str) -> String { eval_on("", source) }

#[test]
fn patterns_tile_by_repetition_and_follow_their_transform() {
    let source = "const tile = make(2, 2); tile.fillStyle = '#f00'; tile.fillRect(0, 0, 1, 2);
        tile.fillStyle = '#00f'; tile.fillRect(1, 0, 1, 2);
        const at = (repetition, x, y, matrix) => { const c = make(); const p = c.createPattern(tile.canvas, repetition);
            if (matrix) p.setTransform(matrix); c.imageSmoothingEnabled = false; c.fillStyle = p; c.fillRect(0, 0, 20, 10); return px(c, x, y); };
        [at('repeat', 4, 5), at('', 5, 5), at(null, 5, 5), at('repeat-x', 4, 5), at('repeat-x', 4, 1),
         at('repeat-y', 4, 1), at('no-repeat', 1, 1), at('no-repeat', 3, 1),
         at('repeat', 4, 0, { e: 1 }), at('repeat', 1, 0, { a: 2 }), at('repeat', 4, 0, { a: Infinity })].join(' ')";
    assert_eq!(eval(source), "255,0,0,255 0,0,255,255 0,0,255,255 0,0,0,0 255,0,0,255 \
        0,0,0,0 0,0,255,255 0,0,0,0 0,0,255,255 255,0,0,255 255,0,0,255");
}

#[test]
fn create_pattern_checks_its_source_and_repetition() {
    let source = "const c = make(), p = c.createPattern(c.canvas, 'repeat'), empty = document.createElement('canvas');
        empty.width = 0;
        [Object.prototype.toString.call(p), p instanceof CanvasPattern, p instanceof CanvasGradient,
         name(() => c.createPattern(c.canvas, 'Repeat')), name(() => c.createPattern(c.canvas, undefined)),
         name(() => c.createPattern(c.canvas)), name(() => c.createPattern(empty, 'repeat')),
         name(() => c.createPattern({}, 'repeat')), c.createPattern(new Image(), 'repeat'),
         name(() => CanvasGradient.prototype.addColorStop.call(p, 0, 'red'))].join('|')";
    assert_eq!(eval(source),
        "[object CanvasPattern]|true|false|SyntaxError|SyntaxError|TypeError|InvalidStateError|TypeError||TypeError");
}

#[test]
fn gradients_take_conic_sweeps_and_reject_non_finite_arguments() {
    let source = "const c = make(10, 10), g = c.createConicGradient(0, 5, 5);
        for (const [at, color] of [[0, '#f00'], [0.5, '#f00'], [0.5, '#00f'], [1, '#00f']]) g.addColorStop(at, color);
        c.fillStyle = g; c.fillRect(0, 0, 10, 10);
        const line = c.createLinearGradient(0, 0, 1, 0);
        [px(c, 5, 8), px(c, 5, 1), c.fillStyle === g,
         name(() => c.createConicGradient(NaN, 0, 0)), name(() => c.createLinearGradient(Infinity, 0, 1, 0)),
         name(() => c.createRadialGradient(0, 0, -1, 0, 0, 1)), name(() => line.addColorStop(NaN, 'red')),
         name(() => line.addColorStop(2, 'red')), name(() => line.addColorStop(0, 'nope'))].join('|')";
    assert_eq!(eval(source),
        "255,0,0,255|0,0,255,255|true|TypeError|TypeError|IndexSizeError|TypeError|IndexSizeError|SyntaxError");
}

#[test]
fn colors_read_back_canonically_and_resolve_current_color() {
    let html = r#"<canvas id=c width=4 height=4 style="color: rgb(0, 128, 0)"></canvas>"#;
    let source = "const ctx = document.getElementById('c').getContext('2d');
        const set = v => { ctx.fillStyle = '#000'; ctx.fillStyle = v; return ctx.fillStyle; };
        ctx.shadowColor = 'currentColor';
        [set('currentColor'), ctx.shadowColor, set('rgba(255, 255, 255, 0.5)'), set('color(srgb 1 0 1)'),
         set({ r: 0, g: 2, b: 0 }), set({ r: 0, g: 1, b: 0, a: 0.5 }), set('random(red, blue)'),
         (make().fillStyle = 'currentColor', new OffscreenCanvas(2, 2).getContext('2d'))].slice(0, 7)
         .concat((() => { const o = new OffscreenCanvas(2, 2).getContext('2d'); o.fillStyle = '#0f0';
             o.fillStyle = 'rgb(calc(255 * 1em / 1px) 0 0)'; return o.fillStyle; })()).join('|')";
    assert_eq!(eval_on(html, source),
        "#008000|#008000|rgba(255, 255, 255, 0.5)|color(srgb 1 0 1)|#00ff00|rgba(0, 255, 0, 0.5)|#000000|#00ff00");
}

#[test]
fn round_rects_take_elliptical_radii_and_keep_their_direction() {
    let source = "const c = make(100, 50); c.fillStyle = '#0f0';
        c.roundRect(0, 0, 100, 50, { x: 40, y: 10 }); c.fill();
        const corner = [px(c, 5, 1), px(c, 45, 1), px(c, 1, 25)];
        const d = make(100, 50); d.roundRect(0, 0, 50, 50, [0]); d.roundRect(100, 50, -50, -50, [0]);
        d.roundRect(0, 25, 100, -25, [0]); d.roundRect(100, 25, -100, 25, [0]); d.fill();
        corner.concat(px(d, 25, 12), px(d, 75, 37),
            name(() => c.roundRect(0, 0, 9, 9, [new DOMPoint(-1, 1)])), name(() => c.roundRect(0, 0, 9, 9, [])),
            name(() => c.roundRect(0, 0, 9, 9, Infinity)), name(() => c.roundRect(0, 0, 9, 9, { x: 1n }))).join('|')";
    assert_eq!(eval(source), "0,0,0,0|0,255,0,255|0,255,0,255|0,0,0,0|0,0,0,0|RangeError|RangeError|ok|TypeError");
}

#[test]
fn strokes_are_shaped_in_user_space() {
    let source = "const c = make(100, 50); c.strokeStyle = '#0f0'; c.lineWidth = 4;
        c.save(); c.scale(5, 1); c.beginPath(); c.moveTo(5, 15); c.lineTo(5, 35); c.stroke(); c.restore();
        const wide = [px(c, 16, 25), px(c, 34, 25), px(c, 36, 25)];
        const d = make(100, 50); d.lineWidth = 300; d.lineJoin = 'round'; d.strokeStyle = '#0f0';
        d.strokeRect(100, 25, 100, 0);
        const e = make(100, 50); e.lineWidth = 50; e.strokeStyle = '#f00';
        e.arc(50, 50, 50, 0, Math.PI, false); e.stroke();
        const f = make(100, 50); f.arc(50, 25, 60, 0, 1e300); f.fill();
        wide.concat(px(d, 50, 25), px(e, 20, 48), px(f, 1, 1)).join('|')";
    assert_eq!(eval(source), "0,255,0,255|0,255,0,255|0,0,0,0|0,255,0,255|0,0,0,0|0,0,0,255");
}

#[test]
fn point_tests_cover_the_stroke_and_path_objects() {
    let source = "const c = make(100, 50); c.lineWidth = 10; c.rect(10, 10, 40, 20);
        const p = new Path2D(); p.moveTo(60, 10); p.lineTo(90, 10);
        [c.isPointInStroke(8, 20), c.isPointInStroke(30, 20), c.isPointInPath(30, 20), c.isPointInStroke(p, 75, 13),
         c.isPointInStroke(75, 13), name(() => c.isPointInStroke(1))].join('|')";
    assert_eq!(eval(source), "true|false|true|true|false|TypeError");
}

#[test]
fn drawn_images_cast_shadows_from_their_own_alpha() {
    let source = "const src = make(4, 4); src.fillStyle = 'rgba(255, 0, 0, 0.5)'; src.fillRect(0, 0, 2, 4);
        const c = make(20, 10); c.shadowColor = '#00f'; c.shadowOffsetX = 8; c.drawImage(src.canvas, 0, 0);
        [px(c, 1, 1), px(c, 9, 1), px(c, 11, 1), (c.shadowBlur = 1e6, c.shadowBlur)].join('|')";
    assert_eq!(eval(source), "255,0,0,128|0,0,255,128|0,0,0,0|1000000");
}

#[test]
fn layers_composite_as_one_image_and_reject_misnesting() {
    let source = "const c = make(); c.fillStyle = '#f00'; c.globalAlpha = 0.5; c.beginLayer();
        const inside = c.globalAlpha; c.fillRect(0, 0, 10, 10); c.fillRect(0, 0, 10, 10);
        const open = name(() => c.getImageData(0, 0, 1, 1));
        const restore = name(() => c.restore()); c.endLayer();
        const d = make(); d.save(); const bare = name(() => d.endLayer()); d.beginLayer();
        d.save(); const early = name(() => d.endLayer()); d.restore(); d.reset();
        [inside, open, restore, px(c, 2, 2), c.globalAlpha, bare, early, name(() => d.getImageData(0, 0, 1, 1))].join('|')";
    assert_eq!(eval(source),
        "1|InvalidStateError|InvalidStateError|255,0,0,128|0.5|InvalidStateError|InvalidStateError|ok");
}

#[test]
fn filters_change_each_drawing_and_keep_invalid_values_out() {
    let source = "const c = make(40, 20); c.filter = 'invert(1)'; c.fillStyle = '#f00'; c.fillRect(0, 0, 5, 5);
        const inverted = px(c, 2, 2);
        c.filter = 'blur(2px)'; c.fillRect(20, 5, 10, 10);
        const spread = c.getImageData(18, 10, 1, 1).data[3] > 0;
        c.filter = 'blur(10)'; c.filter = 'inherit'; const kept = c.filter;
        c.filter = 'drop-shadow(10px 0 0 #00f)'; c.fillStyle = '#0f0'; c.fillRect(0, 12, 4, 4);
        [inverted, spread, kept, px(c, 2, 14), px(c, 12, 14)].join('|')";
    assert_eq!(eval(source), "0,255,255,255|true|blur(2px)|0,255,0,255|0,0,255,255");
}

#[test]
fn offscreen_contexts_have_their_own_interface() {
    let source = "const o = new OffscreenCanvas(8, 8), ctx = o.getContext('2d');
        [Object.getPrototypeOf(ctx) === OffscreenCanvasRenderingContext2D.prototype,
         Object.getPrototypeOf(OffscreenCanvasRenderingContext2D.prototype) === Object.prototype,
         ctx instanceof CanvasRenderingContext2D, ctx.canvas === o, o.getContext('2d') === ctx,
         typeof ctx.createPattern, name(() => o.getContext()), name(() => o.getContext('3d')),
         name(() => make().canvas.getContext()), make().createPattern(o, 'repeat') !== null].join('|')";
    assert_eq!(eval(source), "true|true|false|true|true|function|TypeError|TypeError|TypeError|true");
}

#[test]
fn canvas_idl_overloads_and_context_handlers() {
    let source = "const canvas = new OffscreenCanvas(2, 2), ctx = canvas.getContext('2d'), events = [];
        canvas.oncontextlost = canvas.oncontextrestored = e => events.push(e.type);
        canvas.dispatchEvent(new Event('contextlost')); canvas.dispatchEvent(new Event('contextrestored'));
        ctx.setTransform({e: 2});
        [events.join(), ctx.isContextLost(), name(() => ctx.isContextLost.call({})),
         ctx.setTransform.length, ctx.getTransform().e, ctx.createImageData.length,
         ImageData.prototype.propertyIsEnumerable('constructor'), Path2D.prototype.arc.length,
         Path2D.prototype.propertyIsEnumerable('arc'), name(() => Path2D.prototype.arc.call({}, NaN, 0, 0, 0, 0))].join('|')";
    assert_eq!(eval(source), "contextlost,contextrestored|false|TypeError|0|2|1|false|5|true|TypeError");
}

#[test]
fn image_data_arguments_are_checked() {
    let source = "const c = make();
        [name(() => c.getImageData(Infinity, 0, 1, 1)), name(() => c.getImageData(0, 0, 0, 1)),
         name(() => c.createImageData(null)), name(() => c.putImageData(c.createImageData(1, 1), NaN, 0)),
         name(() => new ImageData(10)), name(() => new ImageData(new Uint8ClampedArray(27), 2)),
         name(() => new ImageData(new Uint8ClampedArray(28), 3)), c.createImageData(1, 1).pixelFormat,
         name(() => c.scale()), name(() => c.fillText('a'))].join('|')";
    assert_eq!(eval(source), "TypeError|IndexSizeError|TypeError|TypeError|TypeError|InvalidStateError|IndexSizeError|\
        rgba-unorm8|TypeError|TypeError");
}

#[test]
fn fonts_serialize_canonically_and_text_settings_are_enums() {
    let html = r#"<canvas id=c style="font-size: 30px"></canvas>"#;
    let source = "const ctx = document.getElementById('c').getContext('2d');
        const font = v => { ctx.font = v; return ctx.font; };
        [font('20PX   SERIF'), font('italic 400 12px/2 \"A #2\", sans-serif'), font('10px initial'), font('2em serif'),
         (ctx.fontKerning = 'None', ctx.fontKerning), (ctx.fontKerning = 'none', ctx.fontKerning),
         (ctx.compositeOperation = 0, ctx.globalCompositeOperation = 'clear', ctx.globalCompositeOperation),
         ctx.measureText('').width, ctx.lang].join('|')";
    assert_eq!(eval_on(html, source), "20px serif|italic 12px \"A #2\", sans-serif|italic 12px \"A #2\", sans-serif|\
        60px serif|auto|none|clear|0|inherit");
}

#[test]
fn saves_nest_past_the_old_limit() {
    let source = "const c = make(); for (let i = 1; i <= 500; i++) { c.save(); c.lineWidth = i + 1; }
        for (let i = 0; i < 400; i++) c.restore(); c.lineWidth";
    assert_eq!(eval(source), "101");
}

#[test]
fn typed_colors_are_styles_and_modern_stops_mix_in_oklab() {
    let source = "const c = make(100, 1), hsl = new CSSHSL(CSS.deg(180), 1, 0.5);
        c.fillStyle = hsl; const typed = c.fillStyle;
        const mid = end => { const g = c.createLinearGradient(0, 0, 100, 0);
            g.addColorStop(0, '#f00'); g.addColorStop(1, end); c.fillStyle = g; c.fillRect(0, 0, 100, 1);
            return c.getImageData(25, 0, 1, 1).data; };
        [typed, mid('#008080')[0] < 200, mid('color(srgb 0 0.5 0.5)')[0] > 200].join('|')";
    assert_eq!(eval(source), "#00ffff|true|true");
}

#[test]
fn arcs_of_whole_turns_fill_a_circle_in_either_direction() {
    let source = "const at = (start, end, ccw) => { const c = make(20, 20); c.beginPath(); c.arc(10, 10, 8, start, end, ccw);
            c.fill(); return c.getImageData(10, 5, 1, 1).data[3]; };
        [at(0, 2 * Math.PI, true), at(2 * Math.PI, 0, false), at(0, 0, true), at(0, 0, false)].join('|')";
    assert_eq!(eval(source), "255|255|0|0");
}

#[test]
fn mixed_and_relative_colors_read_back_as_color_functions() {
    let source = "const c = make(); const set = v => { c.fillStyle = v; return c.fillStyle; };
        c.shadowColor = 'color(srgb 1 0 1)';
        [set('color-mix(in srgb, black, rgb(255 0 255))'), set('rgb(from red g r b)'), set('red'), c.shadowColor,
         (c.reset(), c.shadowColor)].join('|')";
    assert_eq!(eval(source), "color(srgb 0.5 0 0.5)|color(srgb 0 1 0)|#ff0000|color(srgb 1 0 1)|rgba(0, 0, 0, 0)");
}

#[test]
fn context_options_convert_before_the_context_mode_is_read() {
    let source = "const c = document.createElement('canvas'); let inner, reads = 0;
        const outer = c.getContext('bitmaprenderer', { get alpha() { reads++; inner = c.getContext('2d'); return false; } });
        const d = document.createElement('canvas'); d.getContext('2d');
        const again = d.getContext('2d', { get willReadFrequently() { reads++; return true; } });
        [outer, inner instanceof CanvasRenderingContext2D, again === d.getContext('2d'), reads].join('|')";
    assert_eq!(eval(source), "|true|true|2");
}

#[test]
fn a_bitmap_renderer_takes_the_bitmaps_size_and_closes_it() {
    let source = "const o = new OffscreenCanvas(4, 2), from = o.getContext('2d'); from.fillStyle = '#f00';
        from.fillRect(0, 0, 4, 2); const bitmap = o.transferToImageBitmap();
        const c = document.createElement('canvas'), r = c.getContext('bitmaprenderer'), to = make(8, 8);
        r.transferFromImageBitmap(bitmap); to.drawImage(c, 0, 0);
        [r instanceof ImageBitmapRenderingContext, r.canvas === c, c.getContext('2d'), bitmap.width,
         px(to, 3, 1), px(to, 4, 1), name(() => r.transferFromImageBitmap(bitmap)),
         name(() => r.transferFromImageBitmap({}))].join('|')";
    assert_eq!(eval(source), "true|true||0|255,0,0,255|0,0,0,0|InvalidStateError|TypeError");
}

#[test]
fn image_data_has_a_pixel_format() {
    let source = "const c = make(2, 1); c.fillStyle = '#f00'; c.fillRect(0, 0, 2, 1);
        const float = c.getImageData(0, 0, 2, 1, { pixelFormat: 'rgba-float16' });
        const read = [float.pixelFormat, float.data[0], float.data[1], float.data[3]];
        float.data[1] = 0.5; c.putImageData(float, 0, 0);
        read.concat(px(c, 0, 0), new ImageData(1, 1).pixelFormat,
            name(() => new ImageData(float.data, 2, 1)),
            name(() => new ImageData(1, 1, { pixelFormat: 'float16' }))).join('|')";
    assert_eq!(eval(source), "rgba-float16|1|0|1|255,128,0,255|rgba-unorm8|InvalidStateError|TypeError");
}

#[test]
fn a_focus_ring_shows_only_for_a_focused_descendant() {
    let html = r#"<canvas id=c width=20 height=20><button id=b>B</button></canvas><button id=o>O</button>"#;
    let source = "const c = document.getElementById('c').getContext('2d'), b = document.getElementById('b');
        const ring = e => { c.clearRect(0, 0, 20, 20); c.beginPath(); c.rect(4, 4, 12, 12); c.drawFocusIfNeeded(e);
            return c.getImageData(4, 10, 1, 1).data[3] > 0; };
        const other = document.getElementById('o');
        const idle = ring(b); b.focus(); const own = ring(b); other.focus();
        [idle, own, ring(other), name(() => c.drawFocusIfNeeded())].join('|')";
    assert_eq!(eval_on(html, source), "false|true|false|TypeError");
}

#[test]
fn ahem_text_draws_its_square_glyphs_and_measures_them() {
    let source = "const c = make(100, 50); c.font = '20px Ahem'; c.fillStyle = '#f00'; c.fillText('X\\tX', 0, 40);
        const m = c.measureText('XX'), near = v => Math.round(v * 10) / 10;
        [m.width, near(m.actualBoundingBoxAscent), near(m.actualBoundingBoxDescent), px(c, 10, 30), px(c, 30, 30), px(c, 50, 30)].join('|')";
    assert_eq!(eval(source), "40|16|4|255,0,0,255|0,0,0,0|255,0,0,255");
}

#[test]
fn wide_strokes_of_an_arc_reach_its_centre_and_stay_out_of_its_gap() {
    let source = "const c = make(100, 50); c.fillStyle = '#0f0'; c.fillRect(0, 0, 100, 50);
        c.lineWidth = 100; c.strokeStyle = '#f00'; c.beginPath(); c.arc(0, 50, 50, 0, -Math.PI / 2, false); c.stroke();
        [px(c, 50, 25), px(c, 1, 48), px(c, 98, 1)].join(' ')";
    assert_eq!(eval(source), "0,255,0,255 0,255,0,255 0,255,0,255");
}

#[test]
fn font_sizes_resolve_line_height_and_root_relative_units() {
    let html = r#"<html style="font-size: 10px"><canvas id=c style="font-size: 30px; line-height: 40px"></canvas></html>"#;
    let source = "const ctx = document.getElementById('c').getContext('2d');
        const font = v => { ctx.font = v; return ctx.font; };
        [font('2lh serif'), font('2rex serif'), font('2rcap serif'), font('2ric serif')].join('|')";
    assert_eq!(eval_on(html, source), "80px serif|10px serif|14px serif|20px serif");
}

/// A TrueType face whose `A` fills its em square, three quarters of it above the baseline.
fn square_font() -> Vec<u8> {
    test_face(750, [1; 4], [0, 1000, 0, -1000, -250, 0, 1000, 0])
}

/// One four-point contour with word coordinates and named hanging and ideographic baselines.
fn test_face(top: i16, flags: [u8; 4], deltas: [i16; 8]) -> Vec<u8> {
    fn words(values: &[i16]) -> Vec<u8> { values.iter().flat_map(|v| v.to_be_bytes()).collect() }
    let mut head = vec![0; 54];
    head[18..20].copy_from_slice(&1000u16.to_be_bytes());
    let mut hhea = vec![0; 36];
    hhea[4..8].copy_from_slice(&words(&[900, -400]));
    hhea[34..36].copy_from_slice(&2u16.to_be_bytes());
    let maxp = [0u32.to_be_bytes().to_vec(), words(&[2])].concat();
    let hmtx = words(&[1000, 0, 1000, 0]);
    // Format 4: `A` is glyph 1.
    let cmap = words(&[0, 1, 3, 1, 0, 12, 4, 32, 0, 4, 4, 1, 0, 65, -1, 0, 65, -1, -64, 1, 0, 0]);
    let mut os2 = vec![0; 78];
    os2[62..64].copy_from_slice(&0x80u16.to_be_bytes());
    os2[68..72].copy_from_slice(&words(&[750, -250]));
    let glyf = [words(&[1, 0, -250, 1000, top, 3, 0]), flags.to_vec(), words(&deltas)].concat();
    let loca = words(&[0, 0, (glyf.len() / 2) as i16]);
    let tags = [words(&[2]), b"hangideo".to_vec()].concat();
    let script = [words(&[1]), b"DFLT".to_vec(), words(&[8, 6, 0, 0, 0, 2, 8, 12, 1, 500, 1, -125])].concat();
    let base = [words(&[1, 0, 8, 0, 4, 4 + tags.len() as i16]), tags, script].concat();
    let tables: [(&[u8; 4], Vec<u8>); 9] = [(b"BASE", base), (b"OS/2", os2), (b"cmap", cmap), (b"glyf", glyf),
        (b"head", head), (b"hhea", hhea), (b"hmtx", hmtx), (b"loca", loca), (b"maxp", maxp)];
    let mut font = [0x0001_0000u32.to_be_bytes().to_vec(), words(&[tables.len() as i16, 128, 3, 16])].concat();
    let mut at = 12 + 16 * tables.len();
    for (tag, data) in &tables {
        font.extend_from_slice(*tag);
        for word in [0, at as u32, data.len() as u32] { font.extend(word.to_be_bytes()); }
        at += data.len().next_multiple_of(4);
    }
    for (_, data) in &tables {
        font.extend_from_slice(data);
        font.resize(font.len().next_multiple_of(4), 0);
    }
    font
}

#[test]
fn text_in_a_script_loaded_face_draws_and_measures_by_its_tables() {
    let source = format!("const face = new FontFace('Square', new Uint8Array({:?})); document.fonts.add(face);
        const c = make(100, 50); c.font = '40px Square'; c.fillStyle = '#0f0'; c.fillText('AA', 0, 30);
        const m = c.measureText('A'), round = v => Math.round(v * 1000) / 1000;
        c.textBaseline = 'top'; const t = c.measureText('A');
        [face.status, px(c, 5, 5), px(c, 75, 35), px(c, 85, 5), c.measureText('AA').width,
         m.fontBoundingBoxAscent, m.fontBoundingBoxDescent, m.emHeightAscent, m.emHeightDescent,
         m.hangingBaseline, m.ideographicBaseline, m.actualBoundingBoxAscent, m.actualBoundingBoxDescent,
         t.actualBoundingBoxAscent, t.actualBoundingBoxDescent, t.alphabeticBaseline].map(v => typeof v === 'number' ? round(v) : v).join(' ')",
        square_font());
    assert_eq!(eval(&source), "loaded 0,255,0,255 0,255,0,255 0,0,0,0 80 30 10 30 10 20 -5 30 10 0 40 -30");
}

#[test]
fn repeated_font_metrics_keep_the_measured_style() {
    let source = format!("const face = new FontFace('Square', new Uint8Array({:?})); document.fonts.add(face);
        const c = make(); c.font = '40px Square';
        let sum = 0, m;
        for (let i = 0; i < 512; ++i) {{
            m = c.measureText('AAAAAAAA');
            sum += m.width + m.fontBoundingBoxAscent + m.fontBoundingBoxDescent + m.emHeightAscent + m.emHeightDescent;
        }}
        c.font = '20px Square'; c.textBaseline = 'top';
        const t = c.measureText('A'), e = c.measureText('');
        [sum, m.hangingBaseline, m.ideographicBaseline, m.actualBoundingBoxAscent, m.actualBoundingBoxDescent,
         t.emHeightAscent, t.emHeightDescent, t.actualBoundingBoxAscent, t.actualBoundingBoxDescent,
         e.fontBoundingBoxDescent, e.actualBoundingBoxAscent, e.actualBoundingBoxDescent].map(Math.round).join(' ')",
        square_font());
    let start = std::time::Instant::now();
    assert_eq!(eval(&source), "204800 20 -5 30 10 0 20 0 20 20 0 0");
    println!("512 font measurements: {:?}", start.elapsed());
}

#[test]
fn repeated_ink_measurements_include_positioned_outlines() {
    let source = format!("const face = new FontFace('Square', new Uint8Array({:?})); document.fonts.add(face);
        const c = make(); c.font = '20px Square';
        let sum = 0;
        for (let i = 0; i < 128; ++i) {{
            const m = c.measureText('AAAA');
            sum += m.width + m.actualBoundingBoxLeft + m.actualBoundingBoxRight
                + m.actualBoundingBoxAscent + m.actualBoundingBoxDescent;
        }}
        Math.round(sum)", square_font());
    let start = std::time::Instant::now();
    assert_eq!(eval(&source), "23040");
    println!("128 ink measurements: {:?}", start.elapsed());
}

#[test]
fn actual_ink_measures_the_curve_and_keeps_the_loaded_face() {
    // The control point reaches one em above the baseline. Its quadratic peaks at half an em.
    let curve = test_face(1000, [1, 0, 1, 1], [0, 500, 500, -1000, 0, 1000, -1000, -250]);
    let source = format!("const face = new FontFace('Arch', new Uint8Array({curve:?})); document.fonts.add(face);
        const c = make(); c.font = '40px Arch';
        const m = c.measureText('A');
        document.fonts.delete(face);
        const r = m.getActualBoundingBox(0, 1);
        [m.width, m.actualBoundingBoxAscent, m.actualBoundingBoxDescent, r.y, r.height]
            .map(v => Math.round(v * 16)).join(' ')");
    assert_eq!(eval(&source), "640 320 160 -320 480");
}

#[test]
fn actual_ink_bounds_retain_fractional_size_and_spacing() {
    let source = format!("const face = new FontFace('Square', new Uint8Array({:?})); document.fonts.add(face);
        const c = make(); c.font = '13.25px Square'; c.letterSpacing = '0.5px';
        c.textAlign = 'right';
        const m = c.measureText('AA'), end = m.getActualBoundingBox(1, 2);
        [m.width, m.actualBoundingBoxLeft, m.actualBoundingBoxRight, m.actualBoundingBoxAscent, m.actualBoundingBoxDescent,
         end.x, end.y, end.width, end.height].map(v => Math.round(v * 16)).join(' ')", square_font());
    assert_eq!(eval(&source), "440 440 -8 159 53 -220 -159 212 212");
}

#[test]
fn image_bitmaps_resolve_in_a_task_and_refuse_sources_without_pixels() {
    let mut page = PageSession::with_transport(Size::new(300., 200.), Default::default(), MockTransport::default());
    page.handle_command(PageCommand::LoadHtml { base_url: "https://canvas.test/".into(), html: "".into() }, &mut FixedTextMeasurer);
    let eval = |source: &str, page: &mut PageSession| {
        let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
        events.into_iter().find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { value, .. }) => Some(value),
            _ => None,
        }).expect("a result")
    };
    eval("globalThis.log = [];
        const huge = document.createElement('canvas'); huge.width = huge.height = 100000000;
        const data = new ImageData(new Float16Array([1, 0.5, 0, 1]), 1, 1, { pixelFormat: 'rgba-float16' });
        const run = (what, source) => createImageBitmap(source).then(b => {
            const c = document.createElement('canvas').getContext('2d'); c.drawImage(b, 0, 0);
            log.push(what + ' ' + c.getImageData(0, 0, 1, 1).data.join(','));
        }, e => log.push(what + ' ' + e.name));
        run('float16', data); run('huge', huge); run('video', document.createElement('video'));
        Promise.resolve().then(() => log.push('microtask'));", &mut page);
    page.poll_until_idle(&mut FixedTextMeasurer, std::time::Duration::from_secs(1));
    assert_eq!(eval("log.join('|')", &mut page), "huge InvalidStateError|video InvalidStateError|microtask|float16 255,128,0,255");
}

#[test]
fn wide_and_float_canvases_keep_colours_beyond_srgb() {
    let source = "const wide = (settings) => { const c = document.createElement('canvas'); c.width = c.height = 1;
            return c.getContext('2d', settings); };
        const p3 = wide({ colorSpace: 'display-p3' }); p3.fillStyle = '#f00'; p3.fillRect(0, 0, 1, 1);
        const deep = wide({ colorType: 'float16' }); deep.fillStyle = 'color(display-p3 1 0 0)'; deep.fillRect(0, 0, 1, 1);
        const floats = deep.getImageData(0, 0, 1, 1, { pixelFormat: 'rgba-float16' }).data;
        [px(p3, 0, 0), p3.getImageData(0, 0, 1, 1, { colorSpace: 'srgb' }).data.join(','),
         floats instanceof Float16Array, floats[0] > 1, floats[1] < 0, deep.getContextAttributes().colorType,
         p3.canvas.toDataURL() !== wide().canvas.toDataURL()].join(' ')";
    assert_eq!(eval(source), "234,51,35,255 255,0,0,255 true true true float16 true");
}

#[test]
fn offscreen_canvases_detach_when_transferred() {
    let source = "const a = new OffscreenCanvas(3, 2), drawn = new OffscreenCanvas(1, 1), placeholder = document.createElement('canvas');
        drawn.getContext('2d');
        const b = structuredClone(a, { transfer: [a] });
        placeholder.width = 4; placeholder.transferControlToOffscreen();
        [b.width, b.height, a.width, name(() => a.getContext('2d')), name(() => structuredClone(a, { transfer: [a] })),
         name(() => structuredClone(drawn, { transfer: [drawn] })), name(() => structuredClone(b)),
         name(() => placeholder.getContext('2d')), name(() => placeholder.width = 9), placeholder.width].join(' ')";
    assert_eq!(eval(source),
        "3 2 0 InvalidStateError DataCloneError InvalidStateError DataCloneError InvalidStateError InvalidStateError 4");
}

#[test]
fn small_caps_change_how_text_is_set() {
    let source = "const c = make(), width = t => c.measureText(t).width;
        c.font = '32px serif'; const plain = width('ab'), capitals = width('AB');
        c.fontVariantCaps = 'small-caps'; const small = width('ab'), kept = width('AB');
        c.fontVariantCaps = 'normal'; c.font = 'small-caps 32px serif';
        [small < plain, kept === capitals, width('ab') === small].join(' ')";
    assert_eq!(eval(source), "true true true");
}
