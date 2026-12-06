    use super::*;
    use crate::splash_host::{splash_host_respond, take_splash_host_requests, SplashRespondOutcome};
    use crate::widget_async::{set_splash_theme, set_splash_theme_script, SplashThemeScript};

    fn host_script(title: &str) -> SplashThemeScript {
        SplashThemeScript {
            theme: format!("mod.theme.test_title = {title}"),
            widgets: String::new(),
        }
    }

    fn new_splash(cx: &mut Cx) -> Splash {
        cx.with_vm(|vm| {
            crate::script_mod(vm);
            let value = vm.eval(makepad_script::script! {use mod.widgets.* Splash{}});
            Splash::script_from_value(vm, value)
        })
    }

    fn module_value(cx: &mut Cx, splash: &Splash, module: LiveId, key: LiveId) -> ScriptValue {
        cx.with_script_vm_id(splash.vm_id, |vm| {
            let module = vm.module(module);
            vm.value(module, key)
        })
    }

    /// The isolate's `theme.test_title`, once its theme proves intact.
    fn theme_token(cx: &mut Cx, splash: &Splash) -> Option<u32> {
        assert!(module_value(cx, splash, id!(theme), id!(beveling)).as_f64().is_some(), "the host script lost the theme's own values");
        module_value(cx, splash, id!(theme), id!(test_title)).as_color()
    }

    /// The token as the body's own functions see it.
    fn seen_token(cx: &mut Cx, splash: &mut Splash) -> Option<u32> {
        assert!(splash.call_script_fn(cx, id!(record), &[]));
        module_value(cx, splash, id!(state), id!(seen)).as_color()
    }

    fn is_on_theme(cx: &mut Cx, splash: &Splash, theme: LiveId) -> bool {
        cx.with_script_vm_id(splash.vm_id, |vm| {
            let themes = vm.module(id!(themes));
            vm.value(themes, theme).as_object() == Some(vm.module(id!(theme)))
        })
    }

    fn timers(cx: &Cx, heap: usize) -> usize {
        cx.script_data.timers.timers.iter().filter(|t| t.callback.heap_key() == heap).count()
    }

    /// Restyles an isolate the host's change left stale, returning the script errors that raised.
    fn restyle(cx: &mut Cx, splash: &mut Splash) -> Vec<String> {
        assert!(splash.needs_restyle(), "the host's change must restyle the isolate");
        cx.with_script_vm_id(splash.vm_id, |vm| vm.capture_errors());
        splash.restyle_theme(cx);
        cx.with_script_vm_id(splash.vm_id, |vm| {
            let mut errors = vm.take_errors();
            // Every eval of a body raises this as the parser auto-closes the prefix's
            // open `View{`; outside a capture, Splash silences it.
            errors.retain(|error| !error.contains("pop_stack_value on empty stack"));
            errors
        })
    }

    const BODY: &str = "mod.state = {seen: nil, count: 0}\n\
        fn record() { mod.state.seen = theme.test_title; }\n\
        fn bump() { mod.state.count += 1 }\n\
        field := TextInput{text: \"original\"}\n\
        label := Label{text: \"x\" draw_text +: {color: theme.test_title}}";

    #[test]
    fn running_isolate_restyles_to_a_new_host_script() {
        set_splash_theme_script(host_script("#x112233"));
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut splash = new_splash(&mut cx);
        splash.set_text(&mut cx, BODY);
        assert_eq!(theme_token(&mut cx, &splash), Some(0x112233ff));
        assert_eq!(seen_token(&mut cx, &mut splash), Some(0x112233ff));
        assert!(!splash.needs_restyle());

        assert!(splash.call_script_fn(&mut cx, id!(bump), &[]));
        let field = splash.view.children.iter().find(|(id, _)| *id == id!(field)).unwrap().1.clone();
        let uid = field.widget_uid();
        field.clone().set_text(&mut cx, "edited");

        set_splash_theme_script(host_script("#x445566"));
        assert_eq!(restyle(&mut cx, &mut splash), Vec::<String>::new());
        assert!(!splash.needs_restyle());
        assert_eq!(theme_token(&mut cx, &splash), Some(0x445566ff));
        assert_eq!(seen_token(&mut cx, &mut splash), Some(0x445566ff), "the body must run again on the new theme");
        assert_eq!(module_value(&mut cx, &splash, id!(state), id!(count)).as_f64(), Some(1.0), "`mod.state` must survive");
        let field = splash.view.children.iter().find(|(id, _)| *id == id!(field)).unwrap().1.clone();
        assert_eq!(field.widget_uid(), uid);
        assert_eq!(field.text(), "edited");
        splash.stop(&mut cx);
    }

    #[test]
    fn switching_away_and_back_restyles_nothing() {
        set_splash_theme(SplashTheme::Light);
        set_splash_theme_script(host_script("#x112233"));
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut splash = new_splash(&mut cx);
        splash.set_text(&mut cx, BODY);

        set_splash_theme(SplashTheme::Dark);
        set_splash_theme(SplashTheme::Light);
        set_splash_theme_script(host_script("#x445566"));
        set_splash_theme_script(host_script("#x112233"));
        assert!(!splash.needs_restyle(), "the same theme and script as before need no restyle");

        set_splash_theme(SplashTheme::Dark);
        assert_eq!(restyle(&mut cx, &mut splash), Vec::<String>::new());
        assert!(is_on_theme(&mut cx, &splash, id!(dark)));
        splash.stop(&mut cx);
    }

    #[test]
    fn restyle_drops_the_previous_runs_timers_and_requests() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut splash = new_splash(&mut cx);
        splash.set_host_tag(&mut cx, Some("restyle-test".into()));
        splash.set_text(
            &mut cx,
            "fn later() { mod.std.start_timeout(60.0, || {}) }\n\
             host.request(\"test.boot\", {}, fn(r) {})\n\
             label := Label{text: \"x\"}",
        );
        let heap = splash.isolate_heap_key(&mut cx).unwrap();
        assert!(splash.call_script_fn(&mut cx, id!(later), &[]));
        assert_eq!(timers(&cx, heap), 1);
        let boot: Vec<_> = take_splash_host_requests().into_iter().filter(|r| r.heap_key == heap).collect();
        assert_eq!(boot.len(), 1);

        set_splash_theme_script(host_script("#x010203"));
        assert_eq!(restyle(&mut cx, &mut splash), Vec::<String>::new());
        assert_eq!(timers(&cx, heap), 0, "a handler's timer from the last run must not outlive it");
        assert!(matches!(
            splash_host_respond(&mut cx, heap, boot[0].req_id, Ok("null")),
            SplashRespondOutcome::NoCallback
        ), "the last run's pending request must not call back into the new one");
        let rerun: Vec<_> = take_splash_host_requests().into_iter().filter(|r| r.heap_key == heap).collect();
        assert_eq!(rerun.len(), 1, "the body's boot request is made again");
        splash.stop(&mut cx);
    }

    #[test]
    fn pinned_isolate_keeps_its_stock_theme() {
        set_splash_theme_script(host_script("#x112233"));
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut splash = new_splash(&mut cx);
        splash.set_theme(&mut cx, Some(SplashTheme::Light));
        splash.set_text(&mut cx, "label := Label{text: \"x\"}");
        assert_eq!(theme_token(&mut cx, &splash), None, "a pinned isolate gets no host script");
        assert!(is_on_theme(&mut cx, &splash, id!(light)));

        set_splash_theme_script(host_script("#x445566"));
        assert!(!splash.needs_restyle(), "the host's changes leave a pinned isolate alone");

        splash.set_theme(&mut cx, None);
        assert_eq!(restyle(&mut cx, &mut splash), Vec::<String>::new());
        assert!(is_on_theme(&mut cx, &splash, id!(dark)), "unpinned, it takes the host's theme");
        assert_eq!(theme_token(&mut cx, &splash), Some(0x445566ff));
        splash.stop(&mut cx);
    }

    #[test]
    fn restricted_isolate_restyles_too() {
        set_splash_theme_script(host_script("#x112233"));
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut splash = new_splash(&mut cx);
        splash.set_text(&mut cx, BODY);
        assert_eq!(seen_token(&mut cx, &mut splash), Some(0x112233ff));

        set_splash_theme_script(host_script("#x445566"));
        // Registering the widgets again needs the resources the trusted boot loaded.
        assert_eq!(restyle(&mut cx, &mut splash), Vec::<String>::new());
        assert_eq!(seen_token(&mut cx, &mut splash), Some(0x445566ff));
        splash.stop(&mut cx);
    }
