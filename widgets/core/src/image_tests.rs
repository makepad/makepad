
    fn test_cx() -> crate::PooledCx {
        crate::checkout_test_cx()
    }
    use super::*;
    use crate::makepad_draw::cx_draw::CxDraw;

    /// Every number worked out here is a half, a quarter or an eighth, but
    /// the aspect it starts from is two lengths divided by the same dpi, so
    /// the comparison is given the slack of that one division.
    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-5
    }

    /// A picture twice as wide as it is tall, with nothing loaded into it:
    /// a placeholder size is a size, and the framing is worked out from the
    /// aspect either way.
    fn wide_picture_in_a_square(cx: &mut Cx) -> Image {
        cx.with_vm(|vm| {
            let source = script! {
                use mod.prelude.widgets.*
                Image{
                    width: Fill height: Fill
                    fit: ImageFit.CropToFill
                    placeholder_width: 200 placeholder_height: 100
                }
            };
            let value = vm.eval(source);
            Image::script_from_value(vm, value)
        })
    }

    /// One pass over a square box. The framing is written during the draw,
    /// so reading it back has to go through the widget's own draw entry
    /// rather than the arithmetic behind it.
    fn draw_once(cx: &mut Cx, image: &mut Image) -> (Vec2f, Vec2f) {
        let size = dvec2(100.0, 100.0);
        let pass = DrawPass::new(cx);
        pass.set_size(cx, size);
        let mut draw_list = DrawList2d::new(cx);
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(cx, &event);
        let mut cx2d = Cx2d::new(&mut draw);
        cx2d.begin_pass(&pass, None);
        draw_list.begin_always(&mut cx2d);
        cx2d.begin_root_turtle(size, Layout::flow_down());
        assert!(image
            .draw_walk(&mut cx2d, &mut Scope::empty(), image.walk)
            .is_done());
        cx2d.end_pass_sized_turtle();
        draw_list.end(&mut cx2d);
        cx2d.end_pass(&pass);
        drop(cx2d);
        (image.draw_bg.fit_scale, image.draw_bg.fit_pan)
    }

    /// The dial's two ends and its middle. At one it is the crop this fit
    /// has always done — a window on half the texture, centred, the sides
    /// cropped off. At zero the window is bigger than the texture, which is
    /// what leaves room over for a bar. Halfway is halfway: bigger than
    /// contain, smaller than cover, still centred.
    #[test]
    fn crop_dials_between_the_whole_picture_and_a_covering_one() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        let mut image = wide_picture_in_a_square(&mut cx);
        for (crop, scale, pan) in [
            (1.0, (0.5, 1.0), (0.25, 0.0)),
            (0.5, (0.75, 1.5), (0.125, -0.25)),
            (0.0, (1.0, 2.0), (0.0, -0.5)),
        ] {
            image.crop = crop;
            let (fit_scale, fit_pan) = draw_once(&mut cx, &mut image);
            assert!(
                close(fit_scale.x, scale.0) && close(fit_scale.y, scale.1),
                "crop {crop}: window {fit_scale:?} is not {scale:?}"
            );
            assert!(
                close(fit_pan.x, pan.0) && close(fit_pan.y, pan.1),
                "crop {crop}: offset {fit_pan:?} is not {pan:?}"
            );
        }
        });
    }

    /// A picture between contain and cover is drawn at a size between the
    /// two, and it has to be the picture's own shape at every one of them —
    /// a dial that squashed in the middle would be a dial nobody could use.
    /// The window narrows on one axis exactly as fast as it widens on the
    /// other, which is what keeps the ratio of the two fixed all the way
    /// along: here the box is square and the picture twice as wide, so the
    /// window is always half as wide as it is tall.
    #[test]
    fn the_dial_never_squashes_the_picture() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        let mut image = wide_picture_in_a_square(&mut cx);
        for crop in [0.0, 0.25, 0.5, 0.75, 1.0] {
            image.crop = crop;
            let (scale, _) = draw_once(&mut cx, &mut image);
            assert!(
                close(scale.x / scale.y, 0.5),
                "crop {crop}: the window is {scale:?}, which is not the picture's shape"
            );
        }
        });
    }

    /// The bar is drawn where the framing left the picture behind, so a
    /// framing that reaches past the texture is the whole of what turns it
    /// on. Out of range is not a second meaning: a dial past its ends is
    /// held at them, and one that is not a number at all is the crop this
    /// fit has always done.
    #[test]
    fn only_a_dialled_back_crop_asks_for_a_bar() {
        crate::on_test_cx(|| {
        fn frames_the_whole_box(scale: Vec2f, pan: Vec2f) -> bool {
            pan.x >= 0.0 && pan.y >= 0.0 && pan.x + scale.x <= 1.0 && pan.y + scale.y <= 1.0
        }
        let mut cx = test_cx();
        let mut image = wide_picture_in_a_square(&mut cx);
        for crop in [1.0, 2.0, f64::INFINITY, f64::NAN] {
            image.crop = crop;
            let (scale, pan) = draw_once(&mut cx, &mut image);
            assert!(frames_the_whole_box(scale, pan), "crop {crop} left a bar");
        }
        for crop in [0.0, 0.99, -1.0] {
            image.crop = crop;
            let (scale, pan) = draw_once(&mut cx, &mut image);
            assert!(!frames_the_whole_box(scale, pan), "crop {crop} left no bar");
        }
        });
    }

    /// Every other fit resizes the rect and hands the picture the whole of
    /// the texture, and the dial is not theirs to read. That is what keeps
    /// the bar off every picture in the library that never asked for one.
    #[test]
    fn the_other_fits_frame_nothing_whatever_the_dial_says() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        let mut image = wide_picture_in_a_square(&mut cx);
        for fit in [
            ImageFit::Size,
            ImageFit::Stretch,
            ImageFit::Horizontal,
            ImageFit::Vertical,
            ImageFit::Smallest,
            ImageFit::Biggest,
            ImageFit::Slice,
        ] {
            image.fit = fit;
            image.crop = 0.0;
            let (scale, pan) = draw_once(&mut cx, &mut image);
            assert!(
                close(scale.x, 1.0) && close(scale.y, 1.0) && close(pan.x, 0.0) && close(pan.y, 0.0),
                "{fit:?} framed the picture: window {scale:?} at {pan:?}"
            );
        }
        });
    }

    /// What a caller gets by writing `Image{}`: no radius, no stroke, a
    /// clear bar colour and a filtered read, which together are the plain
    /// quad this widget has always drawn.
    #[test]
    fn an_unasked_image_is_the_plain_quad() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        let image = cx.with_vm(|vm| {
            crate::script_mod(vm);
            let _ = makepad_platform::shader_error::take();
            Image::script_new_with_default(vm)
        });
        assert_eq!(makepad_platform::shader_error::take(), None, "the image shader failed to compile");
        assert_eq!(image.draw_bg.border_radius, 0.0);
        assert_eq!(image.draw_bg.border_size, 0.0);
        assert_eq!(image.draw_bg.letterbox_color.w, 0.0);
        assert_eq!(image.draw_bg.sample_mode, 0.0);
        assert_eq!(image.crop, 1.0, "the crop it has always done is the one it still does");
        assert_eq!(image.draw_bg.slice_mode, vec2(0.0, 0.0), "a picture nobody sliced asks the shader to slice");
        let slice = image.slice();
        assert!(
            slice.left == 0.0 && slice.top == 0.0 && slice.right == 0.0 && slice.bottom == 0.0,
            "a picture nobody sliced carries an inset: {slice:?}"
        );
        assert_eq!(image.slice_modes(), (ImageSliceEdge::Stretch, ImageSliceCenter::Stretch));
        assert_eq!(image.slice_scale(), (1.0, ImageSliceUnits::Points));
        });
    }

    /// The rounding, the stroke and the bar are read off the draw struct by
    /// the shader, so a name that does not reach a field of it is a setting
    /// that quietly does nothing — the DSL would take it either way and
    /// declare a prop of its own. Building the shader with all four set is
    /// also what turns a mistake in the pixel function into a failed test.
    #[test]
    fn a_rounded_and_stroked_picture_carries_what_the_dsl_wrote() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        let image = cx.with_vm(|vm| {
            crate::script_mod(vm);
            let _ = makepad_platform::shader_error::take();
            let source = script! {
                use mod.prelude.widgets.*
                Image{
                    width: Fill height: Fill
                    fit: ImageFit.CropToFill
                    crop: 0.4
                    slice: Inset{left: 4 top: 5 right: 6 bottom: 7}
                    slice_edge: ImageSliceEdge.Tile
                    slice_center: ImageSliceCenter.Hidden
                    slice_scale: 2.0
                    slice_units: ImageSliceUnits.DevicePixels
                    draw_bg +: {
                        border_radius: 8.0
                        border_size: 1.5
                        border_color: #f00
                        letterbox_color: #000
                        sample_mode: -1.0
                    }
                }
            };
            let value = vm.eval(source);
            Image::script_from_value(vm, value)
        });
        assert_eq!(makepad_platform::shader_error::take(), None, "the image shader failed to compile");
        assert_eq!(image.draw_bg.border_radius, 8.0);
        assert_eq!(image.draw_bg.border_size, 1.5);
        assert_eq!(image.draw_bg.border_color.x, 1.0);
        assert_eq!(image.draw_bg.letterbox_color.w, 1.0);
        assert_eq!(image.draw_bg.sample_mode, -1.0);
        assert_eq!(image.crop, 0.4);
        let slice = image.slice();
        assert_eq!((slice.left, slice.top, slice.right, slice.bottom), (4.0, 5.0, 6.0, 7.0));
        assert_eq!(image.slice_modes(), (ImageSliceEdge::Tile, ImageSliceCenter::Hidden));
        assert_eq!(image.slice_scale(), (2.0, ImageSliceUnits::DevicePixels));
        });
    }

    /// A dial that is not a number is the crop this fit has always done, and
    /// not a window of NaNs: every comparison against one of those is false,
    /// so nothing is a bar, nothing is inside the picture, and the read is
    /// taken nowhere at all.
    #[test]
    fn a_dial_that_is_not_a_number_is_the_crop_it_always_did() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        let mut image = wide_picture_in_a_square(&mut cx);
        image.crop = f64::NAN;
        let (scale, pan) = draw_once(&mut cx, &mut image);
        assert!(
            close(scale.x, 0.5) && close(scale.y, 1.0) && close(pan.x, 0.25) && close(pan.y, 0.0),
            "a dial that is not a number framed {scale:?} at {pan:?}"
        );
        });
    }

    /// The dial, the rounding, the stroke and the bar are all the bitmap
    /// path's. A picture handed a vector source draws through the vector
    /// call and never reaches this shader, so the dial leaves no mark on it
    /// — and that is the one thing the markup accepts without a word, since
    /// the settings are perfectly good names either way.
    #[test]
    fn a_vector_source_is_drawn_by_the_vector_call() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        let mut image = wide_picture_in_a_square(&mut cx);
        // A dial a bitmap of this shape would frame at (1, 2) offset (0, -0.5).
        image.crop = 0.0;
        image
            .load_svg_from_data(
                &mut cx,
                br#"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="100"><rect width="200" height="100" fill="red"/></svg>"#,
            )
            .expect("the vector source loads");
        let (scale, pan) = draw_once(&mut cx, &mut image);
        assert!(
            close(scale.x, 1.0) && close(scale.y, 1.0) && close(pan.x, 0.0) && close(pan.y, 0.0),
            "a vector source reached the bitmap framing: window {scale:?} at {pan:?}"
        );
        });
    }

    /// A plain texture of the given size, installed the way a caller installs
    /// one. Slicing reads only its size; the draw binds it.
    fn install_texture(cx: &mut Cx, image: &mut Image, width: usize, height: usize) {
        let texture = Texture::new_with_format(
            cx,
            TextureFormat::VecBGRAu8_32 {
                width,
                height,
                data: Some(vec![0xff80_8080; width * height]),
                updated: TextureUpdated::Full,
            },
        );
        ImageCacheImpl::set_texture(image, Some(texture), 0);
    }

    /// The catalogue's panel: sixteen texels of border, rounded edges and a
    /// tiled middle, filling the box it is drawn in.
    fn sliced_panel(cx: &mut Cx) -> Image {
        cx.with_vm(|vm| {
            let source = script! {
                use mod.prelude.widgets.*
                Image{
                    width: Fill height: Fill
                    fit: ImageFit.Slice
                    slice: 16
                    slice_edge: ImageSliceEdge.Round
                    slice_center: ImageSliceCenter.Tile
                }
            };
            let value = vm.eval(source);
            Image::script_from_value(vm, value)
        })
    }

    fn at_rest(scale: Vec2f, pan: Vec2f) -> bool {
        close(scale.x, 1.0) && close(scale.y, 1.0) && close(pan.x, 0.0) && close(pan.y, 0.0)
    }

    /// A sliced picture takes the box it is given and is never framed: the
    /// shader's slice branch returns before the framing test, so framing left
    /// anywhere but at rest would be a bar nobody could see the cause of.
    /// What reaches the shader is the inset in texels, the points one of
    /// them is drawn at, and the two modes the markup asked for.
    #[test]
    fn a_sliced_picture_keeps_its_box_and_its_framing_at_rest() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        let mut image = sliced_panel(&mut cx);
        install_texture(&mut cx, &mut image, 64, 64);
        let (scale, pan) = draw_once(&mut cx, &mut image);
        assert!(at_rest(scale, pan), "a sliced picture was framed: window {scale:?} at {pan:?}");
        assert_eq!(image.draw_bg.slice_inset, vec4(16.0, 16.0, 16.0, 16.0));
        assert_eq!(image.draw_bg.slice_texel_points, 1.0);
        assert_eq!(image.draw_bg.slice_mode, vec2(3.0, 3.0), "a tiled middle between rounded edges takes their spacing");
        assert_eq!(image.draw_bg.rect_size, vec2(100.0, 100.0), "a sliced picture did not take its box");
        });
    }

    /// The shader slices whenever `slice_mode.x` is above zero, so every
    /// draw under any other fit has to put it back, or a picture switched
    /// from slicing to another fit would keep drawing sliced.
    #[test]
    fn only_a_sliced_fit_asks_the_shader_to_slice() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        let mut image = sliced_panel(&mut cx);
        install_texture(&mut cx, &mut image, 64, 64);
        draw_once(&mut cx, &mut image);
        assert!(image.draw_bg.slice_mode.x > 0.0, "the sliced picture was not sliced");
        for fit in [
            ImageFit::Size,
            ImageFit::Stretch,
            ImageFit::Horizontal,
            ImageFit::Vertical,
            ImageFit::Smallest,
            ImageFit::Biggest,
            ImageFit::CropToFill,
        ] {
            image.fit = fit;
            draw_once(&mut cx, &mut image);
            assert_eq!(image.draw_bg.slice_mode.x, 0.0, "{fit:?} asked the shader to slice");
        }
        });
    }

    /// With nothing bound there is no texture to measure an inset in, and a
    /// rotated picture is the viewer's own mapping, which slicing would
    /// replace wholesale. Both draw the path they drew before.
    #[test]
    fn an_empty_or_rotated_picture_is_not_sliced() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        let mut image = sliced_panel(&mut cx);
        draw_once(&mut cx, &mut image);
        assert_eq!(image.draw_bg.slice_mode.x, 0.0, "a picture with nothing loaded was sliced");
        install_texture(&mut cx, &mut image, 64, 64);
        image.draw_bg.image_dim_w = 10.0;
        image.draw_bg.image_dim_h = 10.0;
        draw_once(&mut cx, &mut image);
        assert_eq!(image.draw_bg.slice_mode.x, 0.0, "a rotated picture was sliced");
        image.draw_bg.image_dim_w = 0.0;
        draw_once(&mut cx, &mut image);
        assert!(image.draw_bg.slice_mode.x > 0.0, "the same picture unrotated was not sliced");
        });
    }

    /// `Fit` on a sliced picture is the size `ImageFit::Size` would give it,
    /// scaled by what one border texel is drawn at, so a panel that has not
    /// been given a size is the texture as drawn, corners and all.
    #[test]
    fn a_fit_axis_is_the_sliced_picture_at_its_natural_size() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        let mut image = cx.with_vm(|vm| {
            crate::script_mod(vm);
            let source = script! {
                use mod.prelude.widgets.*
                Image{
                    width: Fit height: Fit
                    fit: ImageFit.Slice
                    slice: 16
                    slice_scale: 2.0
                }
            };
            let value = vm.eval(source);
            Image::script_from_value(vm, value)
        });
        install_texture(&mut cx, &mut image, 64, 48);
        draw_once(&mut cx, &mut image);
        assert_eq!(image.draw_bg.rect_size, vec2(128.0, 96.0));
        assert_eq!(image.draw_bg.slice_texel_points, 2.0);
        });
    }

    /// A sprite sheet's cell, or an animated texture's frame, is the part of
    /// the texture being drawn, so the inset is measured inside that window:
    /// here half the width of a 64 by 48 texture, where forty texels a side
    /// cannot fit and both pairs are scaled down to the window they are in.
    #[test]
    fn a_sprite_window_is_sliced_inside_itself() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        let mut image = cx.with_vm(|vm| {
            crate::script_mod(vm);
            let source = script! {
                use mod.prelude.widgets.*
                Image{
                    width: Fill height: Fill
                    fit: ImageFit.Slice
                    slice: 40
                    draw_bg +: {image_scale: vec2(0.5, 1.0)}
                }
            };
            let value = vm.eval(source);
            Image::script_from_value(vm, value)
        });
        install_texture(&mut cx, &mut image, 64, 48);
        draw_once(&mut cx, &mut image);
        assert_eq!(image.draw_bg.slice_inset, vec4(16.0, 24.0, 16.0, 24.0));
        });
    }
