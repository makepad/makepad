
    fn test_cx() -> crate::PooledCx {
        crate::checkout_test_cx()
    }
    use super::*;

    /// The picture's fragment source, compiled for the web backend — the one
    /// whose sampler helpers carry the channel-order correction in their own
    /// names, so the source says which read was asked for.
    fn fragment_source(cx: &mut Cx) -> String {
        cx.with_vm(|vm| {
            crate::script_mod(vm);
            let shader = vm.heap()
                .type_default_for_id(DrawImage::script_type_id_static())
                .expect("the picture's draw shader is registered");
            let source = script! {
                mod.shader.test_compile_draw_source(#(ScriptValue::from(shader)), "glsl", false)
            };
            let value = vm.eval(source);
            let text = vm.heap()
                .string_with(value, |_heap, text| text.to_string())
                .expect("the compiler answers with source");
            assert!(
                !text.starts_with("ERRORS:"),
                "the picture's shader did not compile: {text}"
            );
            assert!(!text.is_empty(), "the picture's shader compiled to nothing");
            plain_locals(&text)
        })
    }

    /// The printer numbers its locals (`l3_sdf`) so two of one name never
    /// clash; the needles below name them as written (`l_sdf`).
    fn plain_locals(src: &str) -> String {
        let b = src.as_bytes();
        let mut out = String::with_capacity(src.len());
        let mut i = 0;
        while i < b.len() {
            let prev_ident = i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_');
            if b[i] == b'l' && !prev_ident {
                let mut j = i + 1;
                while j < b.len() && b[j].is_ascii_digit() {
                    j += 1;
                }
                if j > i + 1 && j < b.len() && b[j] == b'_' {
                    out.push_str("l_");
                    i = j + 1;
                    continue;
                }
            }
            out.push(b[i] as char);
            i += 1;
        }
        out
    }

    /// The one emitted line that mentions `needle`, so a call can be pinned
    /// by what it was handed without pinning the whole of the expression the
    /// compiler wrote around it.
    fn line_with<'a>(source: &'a str, needle: &str) -> &'a str {
        source
            .lines()
            .find(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("nothing in the compiled shader has {needle}"))
    }

    /// The `count` emitted lines from the one that mentions `needle`, for
    /// pinning a branch together with what it returns.
    fn block_from(source: &str, needle: &str, count: usize) -> String {
        let start = source
            .lines()
            .position(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("nothing in the compiled shader has {needle}"));
        source
            .lines()
            .skip(start)
            .take(count)
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The body of the emitted function whose signature line mentions
    /// `needle`, found by counting braces, so an `if` block inside it does
    /// not end it early.
    fn function_body(source: &str, needle: &str) -> String {
        let mut lines = source.lines().skip_while(|line| !line.contains(needle));
        let head = lines
            .next()
            .unwrap_or_else(|| panic!("nothing in the compiled shader has {needle}"));
        let mut depth = head.matches('{').count() as i64 - head.matches('}').count() as i64;
        let mut body = Vec::new();
        for line in lines {
            if depth <= 0 {
                break;
            }
            depth += line.matches('{').count() as i64 - line.matches('}').count() as i64;
            body.push(line);
        }
        body.join("\n")
    }

    /// A sliced picture maps every pixel through its nine parts, and every
    /// read it takes still goes through `sample_at`: the whole-texel snap and
    /// the channel-order-corrected read are what a panel skin shown on the
    /// web target needs just as much as a photograph does. The branch comes
    /// first in `special_color`, before the framing test, which is what keeps a
    /// sliced picture from ever drawing a bar. The tiling and the half-texel
    /// clamp are the axis function's own, so they are pinned there.
    #[test]
    fn a_sliced_picture_reads_through_the_corrected_helper() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        let source = fragment_source(&mut cx);
        let branch = block_from(&source, "rustinst_slice_mode.x > 0.0", 3);
        assert!(
            branch.contains("io_slice_color()"),
            "slicing turned on does not return the sliced colour: {branch}"
        );
        let get_color = function_body(&source, "vec4 io_get_color(");
        let special = block_from(&get_color, "rustinst_slice_mode.x", 3);
        assert!(
            special.contains("io_special_color()"),
            "a sliced picture does not leave the ordinary path: {special}"
        );
        let get_color = function_body(&source, "vec4 io_special_color(");
        let sliced = get_color.find("rustinst_slice_mode.x > 0.0");
        let framed = get_color.find("rustinst_image_dim_w <= 0.0");
        assert!(
            matches!((sliced, framed), (Some(sliced), Some(framed)) if sliced < framed),
            "the slice branch does not come before the framing test: {get_color}"
        );
        let colour = function_body(&source, "vec4 io_slice_color(");
        assert!(
            colour.contains("io_sample_at("),
            "the sliced colour does not read through sample_at: {colour}"
        );
        assert!(!colour.contains("sample2d"), "the sliced colour reads the texture itself: {colour}");
        let axis = function_body(&source, "vec2 io_slice_axis(");
        for call in ["fract(", "floor(", "clamp("] {
            assert!(axis.contains(call), "the slice axis has no {call}: {axis}");
        }
        // `sample2d` is the corrected read on every backend (the `_bgra`
        // twin is gone), so what is pinned is that only `sample_at` takes it,
        // beside the ordinary picture's one direct read.
        let helper = function_body(&source, "vec4 io_sample_at(");
        assert_eq!(
            source.matches("sample2d(").count(),
            1 + helper.matches("sample2d(").count(),
            "a read in the picture's shader skips sample_at: {source}"
        );
        });
    }

    /// The headline behaviour: the picture clips itself to a rounded box and
    /// strokes its own edge, in the shader that draws the picture and
    /// nowhere else.
    #[test]
    fn the_picture_clips_and_strokes_itself() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        let source = fragment_source(&mut cx);
        // The box a view draws: inset by the stroke on all four sides and
        // rounded by the radius the caller wrote.
        let shape = line_with(&source, "Sdf2d_box(l_sdf");
        assert!(
            shape.contains("rustinst_border_radius"),
            "the box is not rounded by border_radius: {shape}"
        );
        assert!(
            shape.contains("rustinst_border_size"),
            "the box is not inset by the stroke: {shape}"
        );
        // The picture is that box's fill, which is what clips it.
        assert!(
            source.contains("Sdf2d_fill_keep_premul(l_sdf"),
            "the picture is not the fill of the box, so nothing clips it"
        );
        // And the edge takes the stroke it was asked for.
        let stroke = line_with(&source, "Sdf2d_stroke(l_sdf");
        assert!(
            stroke.contains("rustinst_border_color"),
            "the edge is not stroked in border_color: {stroke}"
        );
        assert!(
            stroke.contains("rustinst_border_size"),
            "the stroke is not the width asked for: {stroke}"
        );
        // Neither one asked for leaves before any of it, so a picture that
        // wanted no shape draws the quad it always drew.
        let plain = line_with(&source, "rustinst_border_radius <= 0.0");
        assert!(
            plain.contains("rustinst_border_size <= 0.0"),
            "an unasked picture no longer returns before the shape work: {plain}"
        );
        });
    }

    /// `sample_mode` reads the texture a whole texel at a time by snapping
    /// the coordinate to the texel's centre and filtering anyway, never by
    /// asking the sampler for a nearest read: only the corrected read has
    /// its channel order fixed on the web target, where the helper's name is
    /// which read it is, so a nearest one there comes back with red and blue
    /// swapped. Zero reads straight through, as the picture always did.
    #[test]
    fn a_whole_texel_read_snaps_and_keeps_the_channel_order() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        let source = fragment_source(&mut cx);
        assert!(
            source.contains("sample2d("),
            "the picture does not read its texture through the corrected helper"
        );
        // The ordinary picture's one read is direct, and only where no mode is set.
        let ordinary = function_body(&source, "vec4 io_get_color(");
        let gate = ordinary.find("abs(rustinst_sample_mode)");
        let direct = ordinary.find("sample2d(");
        assert!(
            matches!((gate, direct), (Some(gate), Some(direct)) if gate < direct),
            "the direct read is not kept from the whole-texel modes: {ordinary}"
        );
        assert_eq!(ordinary.matches("sample2d(").count(), 1, "{ordinary}");
        assert_eq!(
            source.matches("sample2d(").count(),
            1 + function_body(&source, "vec4 io_sample_at(").matches("sample2d(").count(),
            "a read in the picture's shader skips sample_at"
        );
        // A whole texel is had by snapping, and the snapped coordinate is
        // what gets read.
        let snap = line_with(&source, "l_snapped =");
        assert!(snap.contains("floor("), "the snapped read does not snap: {snap}");
        assert!(
            source.contains("sample2d(tex_image_texture, l_snapped)"),
            "the snapped coordinate is worked out and then not read"
        );
        // Below zero every read is snapped; above zero the number is the
        // device pixel ratio, and the read stays filtered until a texel is
        // drawn more than four device pixels wide.
        let choice = line_with(&source, "rustinst_sample_mode < 0.0");
        assert!(
            choice.contains("l_device_px_per_texel > 4.0"),
            "the four-device-pixel threshold is gone: {choice}"
        );
        let ratio = line_with(&source, "l_device_px_per_texel =");
        assert!(
            ratio.contains("rustinst_sample_mode"),
            "the ratio is not scaled by sample_mode: {ratio}"
        );
        assert!(
            source.contains("rustinst_sample_mode == 0.0"),
            "a picture that asked for nothing no longer reads straight through"
        );
        });
    }

    /// The bar is decided by the FRAMING — `fit_scale` and `fit_pan` — and
    /// not by the coordinate the texture is finally read at, which carries
    /// the caller's own pan and would turn a sprite sheet's cell or a zoomed
    /// viewer into a transparent band. The rotated picture keeps its own
    /// mapping and its own test.
    #[test]
    fn the_framing_is_what_turns_the_bar_on() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        let source = fragment_source(&mut cx);
        // The framing, the test on it and the bar, in the branch that says
        // the picture is not rotated.
        let bar = block_from(&source, "rustinst_image_dim_w <= 0.0", 4);
        assert!(
            bar.contains("rustinst_fit_scale") && bar.contains("rustinst_fit_pan"),
            "the bar is not decided by the framing: {bar}"
        );
        assert!(
            !bar.contains("rustinst_image_pan"),
            "the caller's own pan reaches the bar test: {bar}"
        );
        assert!(
            bar.contains("rustinst_letterbox_color"),
            "past the framing is not the bar colour: {bar}"
        );
        assert!(
            bar.contains("1.0001"),
            "the framing test lost the slack that keeps an edge fragment out of the bar: {bar}"
        );
        // The ordinary picture tests the same framing, before the caller's pan.
        let ordinary = function_body(&source, "vec4 io_get_color(");
        let framed = line_with(&ordinary, "l_framed =");
        assert!(
            framed.contains("rustinst_fit_scale") && framed.contains("rustinst_fit_pan")
                && !framed.contains("rustinst_image_pan"),
            "the ordinary bar is not decided by the framing alone: {framed}"
        );
        assert!(
            ordinary.contains("> 0.5001") && ordinary.contains("rustinst_letterbox_color"),
            "the ordinary picture lost its bar or the slack at its edge: {ordinary}"
        );
        // And the read itself tests nothing: past the edge of an unrotated
        // picture is the edge texel, exactly as it always was.
        let read = block_from(&source, "l_uv = ((var_pos", 2);
        assert!(
            read.contains("io_sample_at"),
            "the unrotated read no longer samples: {read}"
        );
        assert!(
            !read.contains("rustinst_letterbox_color"),
            "the bar moved onto the final coordinate, where a pan would grow one: {read}"
        );
        });
    }

    /// The module's markup names the slice enums, and a name the markup
    /// cannot see is a logged error rather than a failure: the Rust
    /// defaults happen to match, so nothing else would notice. Captured,
    /// the module evaluates clean.
    #[test]
    fn the_image_markup_evaluates_without_script_errors() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        cx.with_vm(|vm| {
            vm.capture_errors();
            crate::script_mod(vm);
            let errors = vm.take_errors();
            assert!(errors.is_empty(), "{errors:#?}");
            let value = crate::script_eval!(vm, {use mod.widgets.* Image{}});
            let image = Image::script_from_value(vm, value);
            assert_eq!(image.slice_edge, ImageSliceEdge::Stretch);
            assert_eq!(image.slice_center, ImageSliceCenter::Stretch);
            assert_eq!(image.slice_units, ImageSliceUnits::Points);
        });
        });
    }
