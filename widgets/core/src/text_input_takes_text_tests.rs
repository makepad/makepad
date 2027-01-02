    use super::*;
    use crate::makepad_draw::cx_draw::CxDraw;
    use crate::makepad_script::script;
    use crate::nav_control::NavControl;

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

    /// Lets the focus asked for change hands the way the platform does once actions drain, and
    /// hands the change to the tree, as the window does.
    fn settle(cx: &mut Cx, root: &WidgetRef, prev: Area) {
        cx.action(());
        cx.handle_actions();
        let focus = cx.key_focus();
        if focus != prev {
            root.handle_event(cx, &Event::KeyFocus(KeyFocusEvent { prev, focus }), &mut Scope::empty());
        }
    }

    /// Tab (or Shift+Tab) as the window hands it to its nav control, which knows nothing of what
    /// it focuses.
    fn tab(cx: &mut Cx, nav: &mut NavControl, root: &WidgetRef, list: DrawListId, shift: bool) {
        let prev = cx.key_focus();
        let key = KeyEvent { key_code: KeyCode::Tab, modifiers: KeyModifiers { shift, ..Default::default() }, ..Default::default() };
        nav.handle_event(cx, &Event::KeyDown(key), list);
        settle(cx, root, prev);
    }

    #[test]
    fn typing_restarts_caret_blink_from_visible() {
        crate::on_test_cx(|| {
            let mut cx_pool = crate::checkout_test_cx();
            let cx = &mut *cx_pool;
            let root = cx.with_vm(|vm| {
                let value = vm.eval(script! { use mod.prelude.widgets.* View{ field := TextInput{} } });
                WidgetRef::script_from_value(vm, value)
            });
            let pass = DrawPass::new(cx);
            pass.set_size(cx, SIZE);
            let mut list = DrawList2d::new(cx);
            draw(cx, &pass, &mut list, &root);
            let field = root.widget(cx, ids!(field));
            let prev = cx.key_focus();
            cx.set_key_focus(field.area());
            settle(cx, &root, prev);
            let timer = || field.borrow::<TextInput>().unwrap().blink_timer.0;
            let tick = |cx: &mut Cx, id| root.handle_event(cx, &Event::Timer(TimerEvent {
                timer_id: id, time: None,
            }), &mut Scope::empty());
            let blink = |cx: &Cx| {
                let input = field.borrow::<TextInput>().unwrap();
                let vars = &input.draw_cursor.draw_vars;
                let blink = vars.dyn_instance_inputs(cx).iter().find(|i| i.id == id!(blink)).unwrap();
                vars.dyn_instances[vars.dyn_instance_start + blink.offset]
            };
            tick(cx, timer());
            field.borrow_mut::<TextInput>().unwrap().animator_cut(cx, ids!(blink.on));
            assert_eq!(blink(cx), 1.0, "start with a fully hidden caret");
            for ch in ["a", "b"] {
                let old = timer();
                root.handle_event(cx, &Event::TextInput(TextInputEvent { input: ch.into(), ..Default::default() }), &mut Scope::empty());
                assert_ne!(timer(), old, "typing restarts the timeout");
                tick(cx, old);
                assert_eq!(blink(cx), 0.0, "typing lights the caret and an old timeout cannot hide it");
            }
            assert_eq!(field.text(), "ab");
            tick(cx, timer());
            assert!(field.borrow::<TextInput>().unwrap().animator_in_state(cx, ids!(blink.on)), "the new timeout resumes blinking");
        });
    }

    /// A field reached with Tab reads as taking typed text: the nav control focuses it with the
    /// plain setter, and the field says so itself from its key focus. Moving on clears it, and a
    /// field turned read-only while focused stops taking text.
    #[test]
    fn a_field_reached_with_tab_takes_typed_text() {
        crate::on_test_cx(|| {
            let mut cx_pool = crate::checkout_test_cx();
            let cx: &mut Cx = &mut cx_pool;
            let (root, mut nav) = cx.with_vm(|vm| {
                let root = vm.eval(script! {
                    use mod.prelude.widgets.*
                    View{
                        width: Fill height: Fill flow: Down
                        save := Button{text: "Save"}
                        name := TextInput{width: 120}
                    }
                });
                let nav = vm.eval(script! {
                    use mod.widgets.*
                    NavControl{}
                });
                (WidgetRef::script_from_value(vm, root), NavControl::script_from_value(vm, nav))
            });
            let pass = DrawPass::new(cx);
            pass.set_size(cx, SIZE);
            let mut list = DrawList2d::new(cx);
            draw(cx, &pass, &mut list, &root);
            let area = |cx: &Cx, id: LiveId| root.widget(cx, &[id]).area();
            let (save, name) = (area(cx, id!(save)), area(cx, id!(name)));
            let list_id = list.id();
            let field = root.widget(cx, &[id!(name)]);
            assert!(!field.borrow::<TextInput>().unwrap().draw_cursor.area().is_valid(cx), "a new field has no caret before focus");
            assert!(!field.borrow::<TextInput>().unwrap().draw_selection.area().is_valid(cx),
                "a collapsed selection draws no band at the insertion point");
            tab(cx, &mut nav, &root, list_id, false);
            assert_eq!(cx.key_focus(), save);
            assert!(!cx.key_focus_takes_text(), "a button takes no typed text");
            tab(cx, &mut nav, &root, list_id, false);
            assert_eq!(cx.key_focus(), name);
            assert!(cx.key_focus_takes_text(), "Tab into the field: it takes typed text");
            field.set_text(cx, "Sample");
            field.borrow_mut::<TextInput>().unwrap().select_all(cx);
            draw(cx, &pass, &mut list, &root);
            assert!(field.borrow::<TextInput>().unwrap().draw_cursor.area().is_valid(cx), "the focused field draws its caret");
            assert!(field.borrow::<TextInput>().unwrap().draw_selection.area().is_valid(cx), "a nonempty selection still draws its band");
            tab(cx, &mut nav, &root, list_id, false);
            let (save, name) = (area(cx, id!(save)), area(cx, id!(name)));
            assert_eq!(cx.key_focus(), save);
            assert!(!cx.key_focus_takes_text(), "Tab on to the button clears it");
            tab(cx, &mut nav, &root, list_id, true);
            assert_eq!(cx.key_focus(), name);
            assert!(cx.key_focus_takes_text(), "Shift+Tab back into the field: typed text again");
            field.borrow_mut::<TextInput>().unwrap().set_is_read_only(cx, true);
            assert!(!cx.key_focus_takes_text(), "the focused field turned read-only takes no text");
            field.borrow_mut::<TextInput>().unwrap().set_is_read_only(cx, false);
            assert!(cx.key_focus_takes_text(), "and editable again, it does");
        });
    }

    /// Select all, undo and redo take the Logo key (a Mac's Cmd, as it reaches a Linux desktop
    /// over Desk Link) everywhere, and Control too off Apple.
    #[test]
    fn the_editing_keys_take_the_logo_key() {
        crate::on_test_cx(|| {
            let mut cx_pool = crate::checkout_test_cx();
            let cx: &mut Cx = &mut cx_pool;
            let root = cx.with_vm(|vm| {
                let root = vm.eval(script! {
                    use mod.prelude.widgets.*
                    View{
                        width: Fill height: Fill flow: Down
                        name := TextInput{width: 120 text: "hello"}
                    }
                });
                WidgetRef::script_from_value(vm, root)
            });
            let pass = DrawPass::new(cx);
            pass.set_size(cx, SIZE);
            let mut list = DrawList2d::new(cx);
            draw(cx, &pass, &mut list, &root);
            let prev = cx.key_focus();
            cx.set_key_focus(root.widget(cx, &[id!(name)]).area());
            settle(cx, &root, prev);
            let field = |cx: &Cx| root.widget(cx, &[id!(name)]);
            let key = |cx: &mut Cx, key_code, modifiers| root.handle_event(cx, &Event::KeyDown(KeyEvent { key_code, modifiers, ..Default::default() }), &mut Scope::empty());
            let logo = KeyModifiers { logo: true, ..Default::default() };
            key(cx, KeyCode::KeyA, logo);
            assert_eq!(field(cx).borrow::<TextInput>().unwrap().selected_text(), "hello", "Logo+A selects all");
            root.handle_event(cx, &Event::TextInput(TextInputEvent { input: "x".into(), ..Default::default() }), &mut Scope::empty());
            assert_eq!(field(cx).text(), "x", "typing replaces the selection");
            key(cx, KeyCode::KeyZ, logo);
            assert_eq!(field(cx).text(), "hello", "Logo+Z undoes");
            key(cx, KeyCode::KeyZ, KeyModifiers { shift: true, ..logo });
            assert_eq!(field(cx).text(), "x", "Logo+Shift+Z redoes");
            let control = KeyModifiers { control: true, ..Default::default() };
            key(cx, KeyCode::KeyZ, control);
            assert_eq!(field(cx).text() == "hello", !cfg!(target_vendor = "apple"), "Control+Z undoes off Apple only");
        });
    }

    /// The platform's IME edits its own copy of the focused field, so it hears of a change with the
    /// event that made it, not with the next draw; it hears nothing twice, and nothing of other fields.
    #[test]
    fn a_focused_field_syncs_its_text_before_the_next_draw() {
        crate::on_test_cx(|| {
            let mut cx_pool = crate::checkout_test_cx();
            let cx = &mut *cx_pool;
            let root = cx.with_vm(|vm| {
                let value = vm.eval(script! { use mod.prelude.widgets.* View{ flow: Down field := TextInput{} other := TextInput{} } });
                WidgetRef::script_from_value(vm, value)
            });
            let pass = DrawPass::new(cx);
            pass.set_size(cx, SIZE);
            let mut list = DrawList2d::new(cx);
            draw(cx, &pass, &mut list, &root);
            let (field, other) = (root.text_input(cx, ids!(field)), root.text_input(cx, ids!(other)));
            let prev = cx.key_focus();
            cx.set_key_focus(field.area());
            settle(cx, &root, prev);
            let synced = |cx: &mut Cx| -> Vec<(String, usize)> {
                cx.take_platform_ops().into_iter().filter_map(|op| match op {
                    CxOsOp::SyncImeState { text, selection, .. } => Some((text, selection.end.0)),
                    _ => None,
                }).collect()
            };
            synced(cx);
            let send = |cx: &mut Cx, event: Event| root.handle_event(cx, &event, &mut Scope::empty());
            let key = |key_code| Event::KeyDown(KeyEvent { key_code, ..Default::default() });

            send(cx, Event::TextInput(TextInputEvent { input: "h\u{e9}y".into(), ..Default::default() }));
            assert_eq!(synced(cx), [("h\u{e9}y".to_string(), 3)], "typed text");
            send(cx, key(KeyCode::ArrowLeft));
            assert_eq!(synced(cx), [("h\u{e9}y".to_string(), 2)], "a moved caret");
            send(cx, key(KeyCode::Backspace));
            assert_eq!(synced(cx), [("hy".to_string(), 1)], "a deleted character");
            field.set_text(cx, "");
            assert_eq!(synced(cx), [(String::new(), 0)], "text the app sets");
            field.set_text(cx, "");
            send(cx, key(KeyCode::ArrowLeft));
            other.set_text(cx, "elsewhere");
            assert_eq!(synced(cx), [], "no change, or another field's");
            draw(cx, &pass, &mut list, &root);
            assert_eq!(synced(cx), [], "the draw has nothing left to send");
        });
    }

    /// The platform IME holds the field's text and caret as soon as they change, before any draw;
    /// a field without the keyboard sends nothing.
    #[test]
    fn the_ime_hears_a_change_before_the_next_draw() {
        crate::on_test_cx(|| {
            let mut cx_pool = crate::checkout_test_cx();
            let cx: &mut Cx = &mut cx_pool;
            let root = cx.with_vm(|vm| {
                let value = vm.eval(script! {
                    use mod.prelude.widgets.*
                    View{width: Fill height: Fill flow: Down field := TextInput{} other := TextInput{}}
                });
                WidgetRef::script_from_value(vm, value)
            });
            let pass = DrawPass::new(cx);
            pass.set_size(cx, SIZE);
            let mut list = DrawList2d::new(cx);
            draw(cx, &pass, &mut list, &root);
            let field = root.widget(cx, ids!(field));
            let prev = cx.key_focus();
            cx.set_key_focus(field.area());
            settle(cx, &root, prev);
            draw(cx, &pass, &mut list, &root);
            let held = |cx: &Cx| {
                let state = cx.keyboard.ime_text_state();
                (state.text.clone(), state.selection.start.0, state.selection.end.0)
            };
            let caret = |index| Cursor { index, prefer_next_row: false };

            root.handle_event(cx, &Event::TextInput(TextInputEvent { input: "h\u{e9}y".into(), ..Default::default() }), &mut Scope::empty());
            assert_eq!(held(cx), ("h\u{e9}y".into(), 3, 3), "typed");
            field.borrow_mut::<TextInput>().unwrap().set_selection(cx, Selection { anchor: caret(0), cursor: caret(3) });
            assert_eq!(held(cx), ("h\u{e9}y".into(), 0, 2), "selected");
            field.set_text(cx, "");
            assert_eq!(held(cx), (String::new(), 0, 0), "cleared by the app");
            let revision = cx.keyboard.ime_text_state().revision;
            root.widget(cx, ids!(other)).set_text(cx, "other");
            assert_eq!(cx.keyboard.ime_text_state().revision, revision, "a field without the keyboard sends nothing");
        });
    }
