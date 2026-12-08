    use super::*;
    use crate::makepad_draw::cx_draw::CxDraw;
    use crate::makepad_script::script;

    const SIZE: Vec2d = Vec2d { x: 320.0, y: 200.0 };

    fn draw(cx: &mut Cx, pass: &DrawPass, list: &mut DrawList2d, root: &WidgetRef) {
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(cx, &event);
        let mut cx2d = Cx2d::new(&mut draw);
        cx2d.begin_pass(pass, None);
        list.begin_always(&mut cx2d);
        cx2d.begin_root_turtle(SIZE, Layout::flow_down());
        root.draw_all(&mut cx2d, &mut Scope::empty());
        cx2d.end_pass_sized_turtle();
        list.end(&mut cx2d);
        cx2d.end_pass(pass);
    }

    /// A single-line field's placeholder stays on one line, as its text would: wrapped, it made
    /// the field two lines tall and the line centring pushed its first line out of the box.
    #[test]
    fn a_single_line_placeholder_stays_on_one_line_inside_its_field() {
        crate::on_test_cx(|| {
            let mut cx_pool = crate::checkout_test_cx();
            let cx: &mut Cx = &mut cx_pool;
            let root = cx.with_vm(|vm| {
                let value = vm.eval(script! {
                    use mod.prelude.widgets.*
                    View{
                        width: Fill height: Fill flow: Down
                        short := TextInput{width: 120 empty_text: "filter"}
                        long := TextInput{width: 120 empty_text: "filter the chats by their names and what they say"}
                    }
                });
                WidgetRef::script_from_value(vm, value)
            });
            let pass = DrawPass::new(cx);
            pass.set_size(cx, SIZE);
            let mut list = DrawList2d::new(cx);
            draw(cx, &pass, &mut list, &root);
            let field = |cx: &Cx, id: LiveId| root.widget(cx, &[id]).area().rect(cx);
            let (short, long) = (field(cx, id!(short)), field(cx, id!(long)));
            assert!(short.size.y > 0.0);
            assert_eq!(long.size.y, short.size.y, "one line tall, however long the placeholder");
            let input = root.widget(cx, &[id!(long)]);
            let text = input.borrow::<TextInput>().unwrap().text_area.rect(cx);
            assert!(
                text.pos.y >= long.pos.y - 0.5 && text.pos.y + text.size.y <= long.pos.y + long.size.y + 0.5,
                "the placeholder's line {text:?} sits inside the field {long:?}"
            );
        });
    }
