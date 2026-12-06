    use super::*;
    use crate::{
        makepad_draw::cx_draw::CxDraw,
        view::{View, ViewOptimize},
        widget::*,
    };

    /// A pass and a list to draw a page into, the way a window holds one.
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
            let size = dvec2(800.0, 600.0);
            self.pass.set_size(cx, size);
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(cx, &event);
            let mut cx2d = Cx2d::new(&mut draw);
            cx2d.begin_pass(&self.pass, None);
            self.draw_list.begin_always(&mut cx2d);
            self.overlay.begin(&mut cx2d);
            cx2d.begin_root_turtle(size, Layout::flow_down());
            root.draw_all(&mut cx2d, &mut Scope::empty());
            cx2d.end_pass_sized_turtle();
            self.overlay.end(&mut cx2d);
            self.draw_list.end(&mut cx2d);
            cx2d.end_pass(&self.pass);
        }
    }

    fn drawn_cx() -> crate::PooledCx {
        crate::checkout_test_cx()
    }

    /// A page of three buttons, the stand-in for any widget that takes the
    /// pointer with one of its areas.
    fn page(cx: &mut Cx) -> WidgetRef {
        cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    width: 800
                    height: 600
                    flow: Down
                    a := Button{text: "A"}
                    b := Button{text: "B"}
                    c := Button{text: "C"}
                }
            });
            WidgetRef::script_from_value(vm, value)
        })
    }

    /// The page swapped out from under an owner that had no `Drop` to hand
    /// its lock over: the list it drew in is drawn again with the next page,
    /// the lock names nothing drawn, and the next event lets go of it.
    #[test]
    fn a_lock_whose_owner_was_swapped_out_goes_with_the_next_event() {
        crate::on_test_cx(|| {
        let mut cx = drawn_cx();
        let mut target = Target::new(&mut cx);
        let old = page(&mut cx);
        target.draw(&mut cx, &old);
        let held = old.widget(&cx, ids!(b)).area();
        cx.sweep_lock(held);
        drop(old);
        let new = page(&mut cx);
        target.draw(&mut cx, &new);
        assert_eq!(cx.sweep_lock_area(), Some(held), "nothing let go of it when its page went");
        release_orphaned_sweep_locks(&mut cx);
        assert_eq!(cx.sweep_lock_area(), None, "the next event does");
        });
    }

    /// An owner that is still drawn keeps its lock: each draw moves the lock
    /// to the area's fresh handle, so it never reads as left behind.
    #[test]
    fn a_lock_whose_owner_still_draws_is_kept() {
        crate::on_test_cx(|| {
        let mut cx = drawn_cx();
        let mut target = Target::new(&mut cx);
        let root = page(&mut cx);
        target.draw(&mut cx, &root);
        let owner = root.widget(&cx, ids!(b)).area();
        cx.sweep_lock(owner);
        for _ in 0..3 {
            target.draw(&mut cx, &root);
            release_orphaned_sweep_locks(&mut cx);
        }
        let owner = root.widget(&cx, ids!(b)).area();
        assert_eq!(cx.sweep_lock_area(), Some(owner), "held by the area the last draw gave it");
        });
    }

    /// Only the lock that names nothing goes. One left under a living lock
    /// goes too, and the living ones keep their order, so the inner overlay
    /// still has the pointer and the outer gets it back when that one lets go.
    #[test]
    fn only_the_locks_that_name_nothing_go_and_the_rest_keep_their_order() {
        crate::on_test_cx(|| {
        let mut cx = drawn_cx();
        let mut target = Target::new(&mut cx);
        let root = page(&mut cx);
        target.draw(&mut cx, &root);
        // The middle of the stack is the last button drawn, so hiding it
        // moves no living area onto the slot its lock names.
        for id in [ids!(a), ids!(c), ids!(b)] {
            let area = root.widget(&cx, id).area();
            cx.sweep_lock(area);
        }
        root.widget(&cx, ids!(c)).set_visible(&mut cx, false);
        target.draw(&mut cx, &root);
        release_orphaned_sweep_locks(&mut cx);
        let a = root.widget(&cx, ids!(a)).area();
        let b = root.widget(&cx, ids!(b)).area();
        assert_eq!(cx.sweep_lock_area(), Some(b), "the innermost living lock is still on top");
        cx.sweep_unlock(b);
        assert_eq!(cx.sweep_lock_area(), Some(a), "the one under it went, the outer one did not");
        cx.sweep_unlock(a);
        assert_eq!(cx.sweep_lock_area(), None);
        });
    }

    /// A lock taken in a list of the owner's own goes as soon as that list is
    /// dropped with it, without waiting for anything to be drawn again.
    #[test]
    fn a_lock_in_a_dropped_draw_list_goes_before_any_redraw() {
        crate::on_test_cx(|| {
        let mut cx = drawn_cx();
        let mut target = Target::new(&mut cx);
        let root = page(&mut cx);
        if let Some(mut view) = root.borrow_mut::<View>() {
            view.set_optimize(&mut cx, ViewOptimize::DrawList);
        }
        target.draw(&mut cx, &root);
        let held = root.widget(&cx, ids!(a)).area();
        cx.sweep_lock(held);
        release_orphaned_sweep_locks(&mut cx);
        assert_eq!(cx.sweep_lock_area(), Some(held), "a drawn owner keeps it");
        drop(root);
        release_orphaned_sweep_locks(&mut cx);
        assert_eq!(cx.sweep_lock_area(), None, "its list went with it, and the lock with the list");
        });
    }
