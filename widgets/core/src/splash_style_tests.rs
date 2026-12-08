    use super::*;
    use crate::desktop_style::{self, DesktopStyle, StyleSheet};
    #[test]
    fn embedded_splash_restyles_its_isolate_without_replacing_edits() {
        let mut cx=Cx::new(Box::new(|_,_|{}));
        let mut splash=cx.with_vm(|vm| {
            crate::script_mod(vm);
            let value=vm.eval(makepad_script::script! {use mod.widgets.* Splash{}});
            Splash::script_from_value(vm,value)
        });
        splash.set_text(&mut cx,"field := TextInput{text: \"original\"}");
        let field=splash.view.children.iter().find(|(id,_)|*id==id!(field)).unwrap().1.clone();
        let uid=field.widget_uid();
        field.clone().set_text(&mut cx,"edited document");
        cx.with_vm(|vm| {
            desktop_style::install(vm,StyleSheet::load(DesktopStyle::Macos.sheet(true)));
            let source=splash.script_source();
            splash.script_apply(vm,&Apply::ScriptReapply,&mut Scope::empty(),source.into());
        });
        splash.eval_styled_body(&mut cx,true);
        let field=splash.view.children.iter().find(|(id,_)|*id==id!(field)).unwrap().1.clone();
        assert_eq!(field.widget_uid(),uid);
        assert_eq!(field.text(),"edited document");
        cx.with_script_vm_id(splash.vm_id,|vm| {
            let theme=vm.module(id!(theme));
            assert_eq!(vm.value(theme,id!(color_bg_app)).as_color(),Some(0x28282aff));
        });
        splash.stop(&mut cx);
    }

    fn new_splash(cx: &mut Cx) -> Splash {
        cx.with_vm(|vm| {
            crate::script_mod(vm);
            let value = vm.eval(makepad_script::script! {use mod.widgets.* Splash{}});
            Splash::script_from_value(vm, value)
        })
    }

    /// What a host does on a style change: install the sheet, reapply the
    /// Splash (which notices the new sheet), then let it restyle its isolate.
    fn restyle(cx: &mut Cx, splash: &mut Splash, style: DesktopStyle, dark: bool) {
        cx.with_vm(|vm| {
            desktop_style::install(vm, StyleSheet::load(style.sheet(dark)));
            let source = splash.script_source();
            splash.script_apply(vm, &Apply::ScriptReapply, &mut Scope::empty(), source.into());
        });
        splash.eval_styled_body(cx, true);
    }

    /// A sheet's theme half loads its fonts through `crate_resource`, and an
    /// isolate is stripped of the resource loader before its body first runs.
    /// Without the loader the font member is left without a file and the
    /// isolate's text falls through to the next member of the family.
    #[test]
    fn a_restyle_loads_the_fonts_its_sheet_names_and_leaves_the_body_no_loader() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut splash = new_splash(&mut cx);
        splash.set_text(&mut cx, "label := Label{text: \"under a sheet\"}");
        restyle(&mut cx, &mut splash, DesktopStyle::Ios, false);
        cx.with_script_vm_id(splash.vm_id, |vm| {
            let theme = vm.module(id!(theme));
            let font = vm.value(theme, id!(font_regular)).as_object().unwrap();
            let family = vm.value(font, id!(font_family)).as_object().unwrap();
            let member = vm.value(family, id!(latin)).as_object().unwrap();
            let res = vm.value(member, id!(res));
            assert!(res.as_handle().is_some(), "the sheet's font member has no file: {:?}", res);
            let modules = vm.modules();
            assert!(vm.value(modules, id!(res)).is_nil(), "the body can reach the resource loader");
        });
        splash.stop(&mut cx);
    }

    #[test]
    fn style_reapply_does_not_stack_startup_timers() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut splash = new_splash(&mut cx);
        splash.set_text(
            &mut cx,
            "mod.std.start_interval(60.0, || {})\nlabel := Label{text: \"tick\"}",
        );
        let heap = splash.isolate_heap_key(&mut cx).unwrap();
        let timers = |cx: &Cx| {
            cx.script_data
                .timers
                .timers
                .iter()
                .filter(|t| t.callback.heap_key() == heap)
                .count()
        };
        assert_eq!(timers(&cx), 1);
        assert_eq!(splash.startup_timers.len(), 1);
        restyle(&mut cx, &mut splash, DesktopStyle::Macos, true);
        assert_eq!(
            timers(&cx),
            1,
            "a style change re-arms the body's interval instead of stacking a second one"
        );
        restyle(&mut cx, &mut splash, DesktopStyle::Windows, false);
        assert_eq!(timers(&cx), 1);
        assert_eq!(splash.startup_timers.len(), 1);
        splash.stop(&mut cx);
        assert_eq!(timers(&cx), 0);
    }

    #[test]
    fn style_reapply_keeps_body_module_state() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut splash = new_splash(&mut cx);
        splash.set_text(
            &mut cx,
            "mod.state = {count: 0}\nfn bump() { mod.state.count += 1 }\nlabel := Label{text: \"x\"}",
        );
        let count = |cx: &mut Cx, splash: &mut Splash| {
            cx.with_script_vm_id(splash.vm_id, |vm| {
                let state = vm.module(id!(state));
                vm.value(state, id!(count)).as_f64()
            })
        };
        assert!(splash.call_script_fn(&mut cx, id!(bump), &[]));
        assert_eq!(count(&mut cx, &mut splash), Some(1.0));
        assert!(splash.body_modules.contains(&id!(state)), "{:?}", splash.body_modules);
        restyle(&mut cx, &mut splash, DesktopStyle::Macos, true);
        assert_eq!(
            count(&mut cx, &mut splash),
            Some(1.0),
            "the body's `mod.state` must survive a style change, not restart at its literal"
        );
        // The re-run's redefined `fn` works against the restored state.
        assert!(splash.call_script_fn(&mut cx, id!(bump), &[]));
        assert_eq!(count(&mut cx, &mut splash), Some(2.0));
        splash.stop(&mut cx);
    }
