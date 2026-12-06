    use super::*;

    /// The host's live edit, as `app_main` makes it: the edited source evaluated again in
    /// reload mode and applied to the tree with `Apply::Reload`, in the host's VM.
    fn live_edit(cx: &mut Cx, host: &WidgetRef, value: fn(&mut ScriptVm) -> ScriptValue) {
        cx.reload_generation += 1;
        cx.with_vm(|vm| {
            let value = vm.with_reload(value);
            host.clone().script_apply(vm, &Apply::Reload, &mut Scope::empty(), value);
        });
    }

    fn child(view: &View, id: LiveId) -> WidgetRef {
        view.children.iter().find(|(child, _)| *child == id).unwrap().1.clone()
    }

    /// A live edit walks the host's tree in the host's VM. A Splash in it holds a tree its
    /// isolate made, in the isolate's heap: the walk updates the Splash's own fields (the
    /// slot its host gives it), and the isolate takes the edit in its own VM, running its
    /// body again on its next draw.
    #[test]
    fn a_live_edit_stops_at_the_splash_and_the_isolate_takes_it_in_its_own_vm() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let host = cx.with_vm(|vm| {
            crate::script_mod(vm);
            let value = vm.eval(makepad_script::script! {
                use mod.prelude.widgets.* View{surface := Splash{width: Fill height: Fit}}
            });
            WidgetRef::script_from_value(vm, value)
        });
        let surface = child(&host.borrow::<View>().unwrap(), id!(surface));
        surface.set_text(&mut cx, "field := TextInput{text: \"original\"}");
        let field = child(&surface.borrow::<Splash>().unwrap().view, id!(field));
        let uid = field.widget_uid();
        field.clone().set_text(&mut cx, "edited");
        let isolate_heap = surface.borrow_mut::<Splash>().unwrap().isolate_heap_key(&mut cx).unwrap();
        assert_eq!(field.script_source_heap_key(), isolate_heap, "premise: the isolate made the body's widgets");

        live_edit(&mut cx, &host, |vm| {
            vm.eval(makepad_script::script! {
                use mod.prelude.widgets.* View{surface := Splash{width: Fill height: Fill}}
            })
        });
        let mut splash = surface.borrow_mut::<Splash>().unwrap();
        assert_eq!(splash.walk(&mut cx).height, Size::fill(), "the edit reaches the Splash's own fields");
        assert_ne!(splash.reloaded_at, cx.reload_generation, "its next draw runs the body again");

        // What its draw does after the pass.
        splash.eval_styled_body(&mut cx, true);
        assert_eq!(splash.walk(&mut cx).height, Size::fill(), "the body's run keeps the host's slot");
        let field = child(&splash.view, id!(field));
        assert_eq!(field.widget_uid(), uid, "the isolate's tree is the one it had");
        assert_eq!(field.text(), "edited", "runtime state survives the edit");
        assert_eq!(field.script_source_heap_key(), isolate_heap, "and the isolate applied it");
        splash.stop(&mut cx);
    }
