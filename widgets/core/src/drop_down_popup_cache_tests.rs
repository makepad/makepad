    use super::*;
    use crate::makepad_script::script;
    use crate::makepad_platform::ScriptApply;

    /// A module rebuild hands every dropdown a fresh popup template, and so
    /// a fresh cache key. The menu built for the old key went on living in
    /// the cache with its item template's tree and its draw list -- one more
    /// per rebuild, for the life of the process. Now the last dropdown off a
    /// key takes the menu with it, and a dropped dropdown does the same.
    #[test]
    fn a_dropdown_lets_go_of_the_menu_its_old_template_earned() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| crate::script_mod(vm));
        let build = |cx: &mut Cx| {
            cx.with_vm(|vm| {
                vm.eval(script! {
                    use mod.prelude.widgets.*
                    DropDown{ popup_menu: PopupMenuFlat{} }
                })
            })
        };
        let first = build(&mut cx);
        let mut widget = cx.with_vm(|vm| WidgetRef::script_from_value(vm, first));
        assert_eq!(DropDown::popup_menu_cache_len(&mut cx), 1, "the first template earned no menu");
        // The same widget applied from a second template object, which is
        // what a rebuild does to every dropdown in the tree.
        let second = build(&mut cx);
        assert_ne!(first.as_object(), second.as_object(), "the second build is the same object; the test proves nothing");
        cx.with_vm(|vm| widget.script_apply(vm, &Apply::ScriptReapply, &mut Scope::empty(), second));
        assert_eq!(DropDown::popup_menu_cache_len(&mut cx), 1, "the old template's menu stayed in the cache");
        drop(widget);
        assert_eq!(DropDown::popup_menu_cache_len(&mut cx), 0, "a dropped dropdown left its menu behind");
    }

    /// Two dropdowns on one template share one menu, and it stays as long as
    /// either of them stands on it.
    #[test]
    fn a_shared_menu_stays_until_the_last_dropdown_lets_go() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| crate::script_mod(vm));
        let (a, b) = cx.with_vm(|vm| {
            let value = vm.eval(script! {
                use mod.prelude.widgets.*
                View{ one := DropDown{} two := DropDown{} }
            });
            let root = WidgetRef::script_from_value(vm, value);
            (root.clone(), root)
        });
        assert_eq!(DropDown::popup_menu_cache_len(&mut cx), 1, "two dropdowns on one template should share one menu");
        drop(a);
        assert_eq!(DropDown::popup_menu_cache_len(&mut cx), 1, "the menu went while a dropdown still stood on it");
        drop(b);
        assert_eq!(DropDown::popup_menu_cache_len(&mut cx), 0);
    }
