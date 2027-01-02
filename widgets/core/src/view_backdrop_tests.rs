    use super::*;
    use crate::makepad_draw::cx_draw::CxDraw;

    const SIZE: DVec2 = dvec2(400.0, 300.0);

    /// A window-less pass with the overlay a window keeps.
    fn draw(cx: &mut Cx, root: &WidgetRef, pass: &DrawPass, body: &mut DrawList2d, overlay: &Overlay) {
        pass.set_size(cx, SIZE);
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(cx, &event);
        let mut cx2d = Cx2d::new(&mut draw);
        cx2d.begin_pass(pass, None);
        body.begin_always(&mut cx2d);
        overlay.begin(&mut cx2d);
        cx2d.begin_root_turtle(SIZE, Layout::flow_down());
        root.draw_all(&mut cx2d, &mut Scope::empty());
        cx2d.end_pass_sized_turtle();
        overlay.end(&mut cx2d);
        body.end(&mut cx2d);
        cx2d.end_pass(pass);
    }

    /// The list a view drew in this redraw. A view's area is a rect area
    /// (its place in the list), not a draw call's instance, so it is read
    /// as any area: valid this redraw, and its list.
    fn list_of(cx: &Cx, area: Area) -> DrawListId {
        assert!(area.is_valid(cx), "drawn this redraw");
        area.draw_list_id().expect("drawn")
    }

    #[test]
    fn a_pane_of_glass_and_what_is_in_it_draw_over_the_body() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(crate::script_mod);
        let root = cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    width: Fill
                    height: Fill
                    flow: Down
                    pane := View{
                        width: 200.
                        height: 100.
                        show_bg: true
                        backdrop: true
                        inner := View{width: 50. height: 20. show_bg: true}
                    }
                    plain := View{width: 200. height: 100. show_bg: true}
                }
            });
            WidgetRef::script_from_value(vm, value)
        });
        let pass = DrawPass::new(&mut cx);
        let mut body = DrawList2d::new(&mut cx);
        let overlay = cx.with_vm(|vm| Overlay::script_new(vm));
        draw(&mut cx, &root, &pass, &mut body, &overlay);
        draw(&mut cx, &root, &pass, &mut body, &overlay);

        let pane = root.widget(&cx, ids!(pane));
        let pane = pane.borrow::<View>().unwrap();
        let inner = root.widget(&cx, ids!(inner));
        let inner = inner.borrow::<View>().unwrap();
        let plain = root.widget(&cx, ids!(plain));
        let plain = plain.borrow::<View>().unwrap();
        let glass = pane.backdrop_list.as_ref().map(|list| list.id());
        assert!(glass.is_some(), "the pane opened an overlay of its own");
        assert_eq!(Some(list_of(&cx, pane.area)), glass, "its face is on it");
        assert_eq!(Some(list_of(&cx, inner.area)), glass, "and so is what is in it");
        assert_eq!(list_of(&cx, plain.area), body.id(), "a view that does not ask stays in the body");
        assert!(plain.backdrop_list.is_none());
        assert!(!pane.backdrop_open, "the overlay is closed when the pane is done");
    }

    /// Where each list under the window's overlay paints, first to last.
    fn paint_order(cx: &Cx, overlay: &Overlay) -> Vec<DrawListId> {
        let list = &cx.draw_lists[overlay.draw_list.id()];
        let order: Vec<usize> = match &list.draw_item_reorder {
            Some(order) => order.clone(),
            None => (0..list.draw_items.len()).collect(),
        };
        order.into_iter().filter_map(|i| list.draw_items[i].sub_list()).collect()
    }

    /// A popup paints over every pane of glass, whether it was opened from a
    /// toolbar pane drawn before the pane it falls over or from inside that
    /// pane itself: the panes are begun under the plain overlays.
    #[test]
    fn a_popup_paints_over_every_pane_wherever_it_was_opened() {
        use crate::drop_down::*;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(crate::script_mod);
        let root = cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    width: Fill
                    height: Fill
                    flow: Down
                    toolbar := View{
                        width: Fill
                        height: Fit
                        show_bg: true
                        backdrop: true
                        top_pick := DropDown{width: 150.}
                    }
                    pane := View{
                        width: Fill
                        height: 250.
                        show_bg: true
                        backdrop: true
                        inner_pick := DropDown{width: 150.}
                    }
                }
            });
            WidgetRef::script_from_value(vm, value)
        });
        let labels = || vec!["One".to_string(), "Two".to_string(), "Three".to_string()];
        root.drop_down(&cx, ids!(top_pick)).set_labels(&mut cx, labels());
        root.drop_down(&cx, ids!(inner_pick)).set_labels(&mut cx, labels());
        let pass = DrawPass::new(&mut cx);
        let mut body = DrawList2d::new(&mut cx);
        let overlay = cx.with_vm(|vm| Overlay::script_new(vm));
        draw(&mut cx, &root, &pass, &mut body, &overlay);
        let panes: Vec<DrawListId> = [ids!(toolbar), ids!(pane)]
            .iter()
            .map(|id| {
                let view = root.widget(&cx, *id);
                let view = view.borrow::<View>().unwrap();
                view.backdrop_list.as_ref().expect("a pane of glass").id()
            })
            .collect();
        let over_the_panes = |cx: &Cx| {
            let order = paint_order(cx, &overlay);
            let last_pane = order.iter().rposition(|id| panes.contains(id)).expect("the panes paint");
            let popups: Vec<usize> = (0..order.len()).filter(|i| !panes.contains(&order[*i])).collect();
            assert!(!popups.is_empty(), "no popup was drawn, so this test proves nothing");
            popups.iter().all(|i| *i > last_pane)
        };

        for pick in [ids!(top_pick), ids!(inner_pick)] {
            let widget = root.widget(&cx, pick);
            widget.borrow_mut::<DropDown>().unwrap().set_active(&mut cx);
            draw(&mut cx, &root, &pass, &mut body, &overlay);
            assert!(over_the_panes(&cx), "the list opened from {pick:?} paints under a pane");
            widget.borrow_mut::<DropDown>().unwrap().set_closed(&mut cx);
            draw(&mut cx, &root, &pass, &mut body, &overlay);
        }
    }

    /// A cached background's inputs are compared every draw, in the two buffers it already has.
    #[test]
    fn a_cached_background_compares_its_inputs_in_place() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(crate::script_mod);
        let root = cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                SolidView{width: 200. height: 100. cache_bg: true}
            });
            WidgetRef::script_from_value(vm, value)
        });
        let pass = DrawPass::new(&mut cx);
        let mut body = DrawList2d::new(&mut cx);
        let overlay = cx.with_vm(|vm| Overlay::script_new(vm));
        // The first draw fills one buffer and the second the other; from then on both are reused.
        draw(&mut cx, &root, &pass, &mut body, &overlay);
        let mut state = |cx: &mut Cx| {
            draw(cx, &root, &pass, &mut body, &overlay);
            let view = root.borrow::<View>().unwrap();
            let cache = view.bg_cache.as_ref().unwrap();
            assert!(!cache.key.is_empty() && cache.scratch_key == cache.key);
            (cache.key.as_ptr(), cache.scratch_key.as_ptr(), cache.rendered_at)
        };
        let first = state(&mut cx);
        assert_eq!(state(&mut cx), first, "the same inputs render nothing and allocate no key");
    }
