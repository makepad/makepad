
    fn test_cx() -> crate::PooledCx {
        crate::checkout_test_cx()
    }
    use super::*;
    use crate::makepad_draw::cx_draw::CxDraw;

    #[test]
    fn cached_view_re_resolves_contextual_width_after_parent_resize() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        let mut view = cx.with_vm(|vm| {
            crate::script_mod(vm);
            View::script_new_with_default(vm)
        });
        view.view_size = Some(dvec2(17.0, 23.0));
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(&mut cx, &event);
        let mut cx = Cx2d::new(&mut draw);
        let declaration = Walk {
            width: Size::Rel {
                base: Base::Parent,
                factor: 0.5,
            },
            height: Size::fit(),
            max_width: Some(FitBound::Abs(300.0)),
            ..Default::default()
        };

        cx.begin_root_turtle(dvec2(200.0, 100.0), Layout::default());
        let first = view.walk_from_previous_size(&cx, declaration);
        assert_eq!(first.width.to_fixed(), Some(100.0));
        assert_eq!(first.height.to_fixed(), Some(23.0));
        assert_eq!(first.max_width, declaration.max_width);
        cx.end_turtle();

        cx.begin_root_turtle(dvec2(400.0, 100.0), Layout::default());
        let resized = view.walk_from_previous_size(&cx, declaration);
        assert_eq!(resized.width.to_fixed(), Some(200.0));
        assert_eq!(resized.height.to_fixed(), Some(23.0));
        cx.end_turtle();
        });
    }

    #[test]
    fn texture_snapshot_detaches_only_a_completed_cache() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        let mut view = cx.with_vm(|vm| {
            crate::script_mod(vm);
            View::script_new_with_default(vm)
        });
        let pass = DrawPass::new(&mut cx);
        let pass_id = pass.draw_pass_id();
        let texture = Texture::new(&mut cx);
        let texture_id = texture.texture_id();
        view.texture_cache = Some(ViewTextureCache {
            pass,
            _depth_texture: Texture::new(&mut cx),
            color_texture: texture,
        });

        cx.passes[pass_id].paint_dirty = true;
        assert!(view.take_texture_snapshot(&mut cx).is_none());
        assert!(view.texture_cache.is_some());

        cx.passes[pass_id].paint_dirty = false;
        cx.passes[pass_id].live_with_parent = true;
        let snapshot = view.take_texture_snapshot(&mut cx).unwrap();
        assert_eq!(snapshot.texture().texture_id(), texture_id);
        assert!(view.texture_cache.is_none());
        assert!(view.force_texture_redraw);
        assert!(cx.passes[pass_id].main_draw_list_id.is_none());
        assert!(matches!(
            cx.passes[pass_id].parent,
            CxDrawPassParent::None
        ));
        assert!(!cx.passes[pass_id].live_with_parent);
        });
    }
