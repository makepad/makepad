    use super::*;
    use crate::makepad_draw::cx_draw::CxDraw;

    const SIZE: Vec2d = Vec2d { x: 400.0, y: 300.0 };

    /// A window-less pass with the overlay a window keeps.
    struct Target {
        pass: DrawPass,
        draw_list: DrawList2d,
        overlay: Overlay,
    }

    impl Target {
        fn new(cx: &mut Cx) -> Self {
            let overlay = cx.with_vm(|vm| Overlay::script_new(vm));
            Target { pass: DrawPass::new(cx), draw_list: DrawList2d::new(cx), overlay }
        }

        fn draw(&mut self, cx: &mut Cx, root: &WidgetRef) {
            self.pass.set_size(cx, SIZE);
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(cx, &event);
            let mut cx2d = Cx2d::new(&mut draw);
            cx2d.begin_pass(&self.pass, None);
            self.draw_list.begin_always(&mut cx2d);
            self.overlay.begin(&mut cx2d);
            cx2d.begin_root_turtle(SIZE, Layout::flow_down());
            root.draw_all(&mut cx2d, &mut Scope::empty());
            cx2d.end_pass_sized_turtle();
            self.overlay.end(&mut cx2d);
            self.draw_list.end(&mut cx2d);
            cx2d.end_pass(&self.pass);
        }
    }

    fn scene(cx: &mut Cx) -> WidgetRef {
        cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    width: Fill
                    height: Fill
                    flow: Down
                    glass := SliderFader{
                        width: 300.
                        backdrop: true
                        draw_bg +: {backdrop_layer: uniform(-1.0)}
                    }
                    plain := SliderFader{
                        width: 300.
                        draw_bg +: {backdrop_layer: uniform(-1.0)}
                    }
                    pane := View{
                        width: 320.
                        height: Fit
                        show_bg: true
                        backdrop: true
                        on_glass := SliderFader{
                            width: 300.
                            backdrop: true
                            draw_bg +: {backdrop_layer: uniform(-1.0)}
                        }
                    }
                }
            });
            WidgetRef::script_from_value(vm, value)
        })
    }

    /// The list an instance was drawn into and the `backdrop_layer` its
    /// draw call carries.
    fn layer_of(cx: &Cx, slider: &Slider, area: Area) -> (DrawListId, f32) {
        let inst = area.valid_instance(cx).expect("drawn").clone();
        let call = cx.draw_lists[inst.draw_list_id].draw_items[inst.draw_item_id]
            .kind
            .draw_call()
            .expect("a draw call");
        let (offset, _) = slider
            .draw_bg
            .draw_vars
            .uniform_range(cx, live_id!(backdrop_layer))
            .expect("the material declares backdrop_layer");
        (inst.draw_list_id, call.dyn_uniforms[offset])
    }

    #[test]
    fn a_backdrop_face_draws_under_the_glass_then_the_glass_over_it() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(crate::script_mod);
        let root = scene(&mut cx);
        let mut target = Target::new(&mut cx);
        target.draw(&mut cx, &root);
        target.draw(&mut cx, &root);

        let glass = root.widget(&cx, ids!(glass));
        let glass = glass.borrow::<Slider>().unwrap();
        let face = glass.draw_bg.area();
        let (body_list, body_layer) = layer_of(&cx, &glass, face);
        let (over_list, over_layer) = layer_of(&cx, &glass, glass.backdrop_area);
        assert_eq!(body_layer, 0.0, "the body's layer is what lies under the glass");
        assert_eq!(over_layer, 1.0, "the second is the glass");
        assert_ne!(body_list, over_list, "and it is drawn on a list of its own");
        assert_eq!(
            Some(over_list),
            glass.backdrop_list.as_ref().map(|list| list.id()),
            "the slider's overlay list"
        );
        assert_eq!(
            face.rect(&cx),
            glass.backdrop_area.rect(&cx),
            "both layers cover the same rect"
        );

        // A face that does not ask is drawn once, as before, and its
        // material keeps whatever it declared.
        let plain = root.widget(&cx, ids!(plain));
        let plain = plain.borrow::<Slider>().unwrap();
        assert_eq!(plain.backdrop_area, Area::Empty);
        assert!(plain.backdrop_list.is_none());
        let (_, plain_layer) = layer_of(&cx, &plain, plain.draw_bg.area());
        assert_eq!(plain_layer, -1.0);

        // On a pane of glass both layers are on the pane's overlay, so the
        // body under the glass is not in the capture: the glass says so.
        let on_glass = root.widget(&cx, ids!(on_glass));
        let on_glass = on_glass.borrow::<Slider>().unwrap();
        let (body_list, body_layer) = layer_of(&cx, &on_glass, on_glass.draw_bg.area());
        let (over_list, over_layer) = layer_of(&cx, &on_glass, on_glass.backdrop_area);
        assert_eq!(body_layer, 0.0);
        assert_eq!(over_layer, 2.0, "the glass over a body that is not in the capture");
        assert_eq!(body_list, over_list, "both on the pane's overlay");
        assert!(on_glass.backdrop_list.is_none(), "no overlay of its own");
    }
