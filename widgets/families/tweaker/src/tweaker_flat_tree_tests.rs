    use crate::widget_tree::WidgetTree;
    use crate::{makepad_draw::*, widget::*};

    // Minimal Widget impl for testing
    struct TestWidget {
        uid: WidgetUid,
        children: Vec<(LiveId, WidgetRef)>,
    }

    impl ScriptApply for TestWidget {
        fn script_apply(
            &mut self,
            _vm: &mut ScriptVm,
            _apply: &Apply,
            _scope: &mut Scope,
            _value: ScriptValue,
        ) {
        }
    }

    impl WidgetNode for TestWidget {
        fn widget_uid(&self) -> WidgetUid {
            self.uid
        }
        fn children(&self, visit: &mut dyn FnMut(LiveId, WidgetRef)) {
            for (name, child) in &self.children {
                visit(*name, child.clone());
            }
        }
        fn walk(&mut self, _cx: &mut Cx) -> Walk {
            Walk::default()
        }
        fn area(&self) -> Area {
            Area::Empty
        }
        fn redraw(&mut self, _cx: &mut Cx) {}
    }

    impl Widget for TestWidget {
        fn draw_walk(&mut self, _cx: &mut Cx2d, _scope: &mut Scope, _walk: Walk) -> DrawStep {
            DrawStep::done()
        }
    }

    fn make_widget(uid: WidgetUid, children: Vec<(LiveId, WidgetRef)>) -> WidgetRef {
        WidgetRef::new_with_inner(Box::new(TestWidget { uid, children }))
    }

    fn name(s: &str) -> LiveId {
        LiveId::from_str_lc(s)
    }

    #[test]
    fn flat_tree_marks_every_tweaker_as_an_inspector_by_its_type() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(crate::script_mod);
        let tree = WidgetTree::default();
        // Two windows, each carrying a real inspector, and in each an app
        // widget that only shares the inspector's name. The nodes are weak,
        // so every widget is held to the end.
        let mut held = Vec::new();
        let mut inspectors = Vec::new();
        for window in ["out_window", "main_window"] {
            let tweaker = WidgetRef::new_with_inner(Box::new(
                cx.with_vm(crate::tweaker::Tweaker::script_new),
            ));
            let namesake_uid = WidgetUid::new();
            let namesake = make_widget(namesake_uid, vec![]);
            let body_uid = WidgetUid::new();
            let body = make_widget(body_uid, vec![(name("tweaker"), namesake.clone())]);
            let window_uid = WidgetUid::new();
            let root = make_widget(
                window_uid,
                vec![(name("body"), body.clone()), (name("tweaker"), tweaker.clone())],
            );
            tree.observe_node(window_uid, name(window), root.clone(), None);
            tree.observe_node(body_uid, name("body"), body.clone(), Some(window_uid));
            tree.observe_node(namesake_uid, name("tweaker"), namesake.clone(), Some(body_uid));
            tree.observe_node(tweaker.widget_uid(), name("tweaker"), tweaker.clone(), Some(window_uid));
            inspectors.push(tweaker.clone());
            held.extend([root, body, namesake, tweaker]);
        }
        let inspector_uids: Vec<u64> = inspectors.iter().map(|w| w.widget_uid().0).collect();
        let rows = tree.flat_tree(&cx);
        assert_eq!(rows.len(), 8);
        for row in &rows {
            assert_eq!(row.inspector, inspector_uids.contains(&row.uid), "row {} {}", row.uid, row.name);
        }
        // Borrowed, as the one hosting a read is: neither its type nor its
        // uid can be read, so nothing marks it and it reads uid 0. The other
        // window's inspector is still marked.
        let host = inspectors[1].borrow_mut::<crate::tweaker::Tweaker>().unwrap();
        let rows = tree.flat_tree(&cx);
        assert_eq!(
            rows.iter().filter(|row| row.inspector).map(|row| row.uid).collect::<Vec<_>>(),
            vec![inspector_uids[0]]
        );
        assert!(rows.iter().any(|row| row.uid == 0 && !row.inspector));
        drop(host);
    }
