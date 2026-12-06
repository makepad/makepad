    use super::*;
    use crate::IsolateWidgets;
    use std::time::{Duration, Instant};

    #[test]
    fn a_prepared_isolate_registers_in_steps_then_runs_a_base_body() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let surface = cx.with_vm(|vm| {
            crate::script_mod(vm);
            let value = vm.eval(makepad_script::script! {use mod.widgets.* Splash{}});
            WidgetRef::script_from_value(vm, value)
        });
        let splash = surface.as_splash();
        splash.set_isolate_widgets(IsolateWidgets::Base);
        splash.set_grants(HostGrants::NONE);
        assert!(!splash.step_isolate_ui(&mut cx), "no isolate to register yet");

        let retire = |cx: &mut Cx, heap| {
            let id = splash.borrow().unwrap().vm_id;
            splash.retire(cx);
            splash.retire(cx);
            assert!(splash.isolate_heap_key(cx).is_none(), "the Splash released its heap");
            assert!(crate::widget_async::splash_vm_base(cx, id).is_none(), "the VM was reclaimed");
            assert!(!cx.with_vm_of_heap(heap, &mut |_| panic!("a retired heap ran a callback")));
            assert!(!splash.step_isolate_ui(cx), "a retired Splash has no more units");
        };

        let start = Instant::now();
        splash.prepare_isolate(&mut cx);
        let cold = start.elapsed();
        let mut cold_steps = 0;
        while splash.step_isolate_ui(&mut cx) {
            cold_steps += 1;
        }
        assert!(cold_steps > 1, "cold registration yielded between units");
        assert!(!splash.step_isolate_ui(&mut cx), "finished cold registration stays finished");
        let heap = splash.isolate_heap_key(&mut cx).unwrap();
        retire(&mut cx, heap);

        let start = Instant::now();
        splash.prepare_isolate(&mut cx);
        let warm = start.elapsed();
        let heap = splash.isolate_heap_key(&mut cx).unwrap();
        splash.prepare_isolate(&mut cx);
        assert_eq!(splash.isolate_heap_key(&mut cx), Some(heap), "preparing twice keeps one isolate");
        let mut steps = 0;
        let mut slowest = (Duration::ZERO, 0);
        loop {
            let start = Instant::now();
            let more = splash.step_isolate_ui(&mut cx);
            let elapsed = start.elapsed();
            steps += 1;
            if elapsed > slowest.0 {
                slowest = (elapsed, steps);
            }
            if !more {
                break;
            }
        }
        eprintln!("Base isolate cold allocation {cold:?}, warm allocation {warm:?}, slowest warm step {} of {steps} took {:?}", slowest.1, slowest.0);
        assert!(steps > 1, "warm registration yielded between units");
        assert!(!splash.step_isolate_ui(&mut cx), "finished registration stays finished");

        splash.borrow_mut().unwrap().set_vm_policy(&mut cx, makepad_script::ScriptVmPolicy::untrusted()).unwrap();
        splash.set_text(&mut cx, r#"SolidView{ H1{text: "x"} }"#);
        let errors = splash.last_errors();
        assert!(errors.is_empty(), "the Base body must build: {errors:?}");
        {
            let inner = splash.borrow().unwrap();
            assert_eq!(inner.granted, HostGrants::NONE);
            let solid = inner.view.children[0].1.borrow::<View>().expect("the SolidView child");
            assert_eq!(solid.children[0].1.text(), "x", "the heading was built");
        }
        splash.set_text(&mut cx, "Markdown{}");
        assert!(!splash.last_errors().is_empty(), "Markdown is outside Base");
        retire(&mut cx, heap);
    }
