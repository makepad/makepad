    use super::*;

    /// Every path that gives guest source to a Splash VM belongs here. A nonempty
    /// cargo manifest would make that source eligible for scoped host grants.
    pub(crate) const GUEST_FUNNELS: &[(&str, fn(&mut Cx, &str) -> Vec<String>)] = &[
        ("Splash body", |cx, source| {
            let mut splash = cx.with_vm(Splash::script_new_with_default);
            splash.set_text(cx, source);
            splash.last_errors.clone()
        }),
        ("Splash reload/restyle body", |cx, source| {
            let mut splash = cx.with_vm(Splash::script_new_with_default);
            splash.set_text(cx, "View{}");
            // A fresh file forces reload to create a body with its own metadata.
            splash.set_debug_name("restyled-funnel");
            splash.body.set(source);
            splash.restyle_theme(cx);
            splash.last_errors.clone()
        }),
        ("validate_splash_body", |cx, source| validate_splash_body(cx, source, false)),
        ("Markdown fenced Splash (AI Chat)", |cx, source| {
            // The rich-text widget delivers the extracted fence through this
            // WidgetRef. Flow's test also runs the actual Markdown parser.
            let item = cx.with_vm(|vm| {
                let value = vm.eval(makepad_script::script! {
                    use mod.widgets.* View{splash_view := Splash{allow_net: true}}
                });
                WidgetRef::script_from_value(vm, value)
            });
            let target = item.widget(cx, ids!(splash_view));
            target.set_text(cx, source);
            target.as_splash().last_errors()
        }),
    ];

    #[derive(Default)]
    struct GuestBodies(Vec<(u16, Option<(String, String)>)>);

    const PROBE_CALL: &str = "mod.guest_funnel_probe.record()";

    // Read provenance in the executing guest so validation can free its VM as usual.
    fn install_probe(vm: &mut ScriptVm) {
        let probe = vm.new_module(id!(guest_funnel_probe));
        vm.add_method(probe, id!(record), &[], |vm, _| {
            for index in 0..vm.body_count() {
                let body = u16::try_from(index).unwrap();
                if vm.body_text(ScriptIp { body, index: 0 }).is_some_and(|(_, text)| text.contains(PROBE_CALL)) {
                    let module = vm.body_module(body);
                    vm.cx_mut().global::<GuestBodies>().0.push((body, module));
                }
            }
            NIL
        });
    }

    #[test]
    fn guest_funnels_evaluate_source_with_an_empty_manifest() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(crate::script_mod);
        cx.global::<crate::widget_hooks::IsolateFamilies>().0.push(install_probe);
        let source = format!("let observed = {PROBE_CALL}");
        for &(funnel, run) in GUEST_FUNNELS {
            let errors = run(&mut cx, &source);
            assert!(errors.is_empty(), "{funnel}: {errors:?}");
            let bodies = std::mem::take(&mut cx.global::<GuestBodies>().0);
            assert!(!bodies.is_empty(), "{funnel} did not execute the guest source");
            for (body, module) in bodies {
                let (manifest, path) = module.unwrap_or_else(|| panic!("{funnel}: missing module for body {body}"));
                assert!(manifest.is_empty(), "{funnel}: guest body {body} ({path}) has manifest {manifest:?}");
            }
        }
        crate::widget_async::gc_dead_splash_isolates(&mut cx);
    }
