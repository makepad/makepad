    use super::*;
    use crate::widget::{DrawStepApi, WidgetRef, WidgetUid};
    use crate::{DrawStep, Widget, WidgetNode};

    fn snapshot_area(cx: &mut Cx) -> (DrawList, Area) {
        let list = DrawList::new(cx);
        let draw_list = &mut cx.draw_lists[list.id()];
        draw_list.redraw_id = 1;
        draw_list.rect_areas.push(CxRectArea {
            rect: Rect { pos: dvec2(32768.0, 32768.0), size: dvec2(200.0, 100.0) },
            draw_clip: (dvec2(32788.0, 32778.0), dvec2(32928.0, 32848.0)),
        });
        let area = Area::Rect(RectArea { draw_list_id: list.id(), rect_id: 0, redraw_id: 1 });
        (list, area)
    }

    fn snapshot_camera() -> Mat4f {
        let mut matrix = Mat4f::identity();
        matrix.v[0] = 2.0;
        matrix.v[5] = 2.0;
        matrix.v[12] = -65000.0;
        matrix.v[13] = -64900.0;
        matrix
    }

    #[test]
    fn snapshot_rect_applies_zoom_and_translation_after_local_clipping() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let (list, area) = snapshot_area(&mut cx);
        list.set_view_transform_self_only(&mut cx, &snapshot_camera());
        assert_eq!(widget_snapshot_rect(&area, &cx), Some(Rect {
            pos: dvec2(576.0, 656.0), size: dvec2(280.0, 140.0),
        }));
        // Canvas hit-testing still receives the original local rectangle.
        assert_eq!(area.clipped_rect(&cx), Rect {
            pos: dvec2(32788.0, 32778.0), size: dvec2(140.0, 70.0),
        });
    }

    #[test]
    fn snapshot_rect_identity_preserves_clipping_and_stale_visibility() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let (list, area) = snapshot_area(&mut cx);
        assert_eq!(widget_snapshot_rect(&area, &cx), widget_screen_rect(&area, &cx));
        cx.draw_lists[list.id()].redraw_id = 2;
        assert_eq!(widget_snapshot_rect(&area, &cx), None);
    }

    #[test]
    fn snapshot_rect_uses_final_child_uniform_without_composing_its_parent() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let parent = DrawList::new(&mut cx);
        let (child, area) = snapshot_area(&mut cx);
        cx.draw_lists[child.id()].codeflow_parent_id = Some(parent.id());
        // Draw-list transforms are absolute. Traversing this parent and
        // multiplying again would send the reported child off the window.
        parent.set_view_transform_self_only(&mut cx, &snapshot_camera());
        child.set_view_transform_self_only(&mut cx, &snapshot_camera());
        assert_eq!(widget_snapshot_rect(&area, &cx), Some(Rect {
            pos: dvec2(576.0, 656.0), size: dvec2(280.0, 140.0),
        }));
    }

    // Minimal Widget impl for testing
    struct TestWidget {
        uid: WidgetUid,
        children: Vec<(LiveId, WidgetRef)>,
        scope: bool,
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
        fn search_scope(&self) -> bool {
            self.scope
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
        WidgetRef::new_with_inner(Box::new(TestWidget {
            uid,
            children,
            scope: false,
        }))
    }

    fn make_widget_skip(uid: WidgetUid, children: Vec<(LiveId, WidgetRef)>) -> WidgetRef {
        WidgetRef::new_with_inner(Box::new(TestWidget {
            uid,
            children,
            scope: true,
        }))
    }

    struct DynamicTestWidget {
        uid: WidgetUid,
        children: std::rc::Rc<std::cell::RefCell<Vec<(LiveId, WidgetRef)>>>,
        scope: bool,
    }

    impl ScriptApply for DynamicTestWidget {
        fn script_apply(
            &mut self,
            _vm: &mut ScriptVm,
            _apply: &Apply,
            _scope: &mut Scope,
            _value: ScriptValue,
        ) {
        }
    }

    impl WidgetNode for DynamicTestWidget {
        fn widget_uid(&self) -> WidgetUid {
            self.uid
        }

        fn search_scope(&self) -> bool {
            self.scope
        }

        fn children(&self, visit: &mut dyn FnMut(LiveId, WidgetRef)) {
            for (name, child) in self.children.borrow().iter() {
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

    impl Widget for DynamicTestWidget {
        fn draw_walk(&mut self, _cx: &mut Cx2d, _scope: &mut Scope, _walk: Walk) -> DrawStep {
            DrawStep::done()
        }
    }

    fn make_dynamic_widget(
        uid: WidgetUid,
        children: std::rc::Rc<std::cell::RefCell<Vec<(LiveId, WidgetRef)>>>,
    ) -> WidgetRef {
        WidgetRef::new_with_inner(Box::new(DynamicTestWidget {
            uid,
            children,
            scope: false,
        }))
    }

    fn make_dynamic_widget_skip(
        uid: WidgetUid,
        children: std::rc::Rc<std::cell::RefCell<Vec<(LiveId, WidgetRef)>>>,
    ) -> WidgetRef {
        WidgetRef::new_with_inner(Box::new(DynamicTestWidget {
            uid,
            children,
            scope: true,
        }))
    }

    fn name(s: &str) -> LiveId {
        LiveId::from_str_lc(s)
    }

    fn stabilize_graph_cache(tree: &WidgetTree) {
        let mut inner = tree.inner.borrow_mut();
        inner.dirty.clear();
        inner.structure_dirty = false;
        inner.names.clear();
        inner.subtree_end.clear();
        inner.scope.clear();
        inner.nodes.clear();
        inner.uid_map.clear();
        inner.path_cache.clear();
    }

    fn cached_path_entry<'a>(
        inner: &'a WidgetTreeInner,
        root_uid: WidgetUid,
        path: &[LiveId],
    ) -> Option<&'a PathCacheEntry> {
        let hash = WidgetTree::path_hash(path);
        inner
            .path_cache
            .get(&root_uid)
            .and_then(|root_cache| root_cache.get(&hash))
            .and_then(|bucket| bucket.iter().find(|entry| entry.path.as_slice() == path))
    }

    // ------------------------------------------------------------------
    // Basic tree construction and lookup
    // ------------------------------------------------------------------

    #[test]
    fn test_observe_and_find_single_node() {
        // A search never matches its own root (`collect_within_graph_with_skip`
        // skips the `is_root` frame), so the node is found from its parent.
        let tree = WidgetTree::default();
        let root_uid = WidgetUid::new();
        let uid = WidgetUid::new();
        let w = make_widget(uid, vec![]);
        let root = make_widget(root_uid, vec![(name("node"), w.clone())]);
        tree.observe_node(root_uid, name("root"), root.clone(), None);
        tree.observe_node(uid, name("node"), w.clone(), Some(root_uid));

        // find_within searches WITHIN a subtree, so a node never answers to
        // its own name from inside itself - the walk skips the root it was
        // handed. Asking the node for itself finds nothing.
        assert!(tree.find_within(uid, &[name("node")]).is_empty());

        // Asking its parent does.
        let found = tree.find_within(root_uid, &[name("node")]);
        assert!(!found.is_empty());
        assert_eq!(found.widget_uid(), uid);
        assert!(tree.find_within(root_uid, &[name("root")]).is_empty());
    }

    /// A lookup made while its match is mutably borrowed (a list's draw step asking for
    /// itself by name: `self.portal_list(cx, ids!(rooms))` under `item.borrow_mut::<PortalList>()`)
    /// finds the widget but cannot read its uid. It must not leave a cached MISS behind:
    /// SBXPLAY's JOIN row never fired because every later `portal_list(rooms)` answered empty.
    #[test]
    fn test_lookup_of_a_borrowed_widget_caches_no_miss() {
        for scope in [true, false] {
            let tree = WidgetTree::default();
            let root_uid = WidgetUid::new();
            let box_uid = WidgetUid::new();
            let list_uid = WidgetUid::new();
            let list = if scope { make_widget_skip(list_uid, vec![]) } else { make_widget(list_uid, vec![]) };
            let boxed = make_widget(box_uid, vec![(name("rooms"), list.clone())]);
            let root = make_widget(root_uid, vec![(name("rooms_box"), boxed.clone())]);
            tree.observe_node(root_uid, name("root"), root.clone(), None);
            tree.observe_node(box_uid, name("rooms_box"), boxed.clone(), Some(root_uid));
            tree.observe_node(list_uid, name("rooms"), list.clone(), Some(box_uid));
            stabilize_graph_cache(&tree);
            {
                let _drawing = list.borrow_mut::<TestWidget>().expect("the list is a TestWidget");
                let found = tree.find_within(root_uid, &[name("rooms")]);
                assert!(!found.is_empty(), "found while borrowed (scope {scope})");
            }
            let found = tree.find_within(root_uid, &[name("rooms")]);
            assert_eq!(found.widget_uid(), list_uid, "found after the borrow ends (scope {scope})");
            assert_eq!(tree.find_all_within(root_uid, &[name("rooms")]).len(), 1);
        }
    }

    #[test]
    fn test_find_within_returns_empty_for_missing() {
        let tree = WidgetTree::default();
        let uid = WidgetUid::new();
        let w = make_widget(uid, vec![]);
        tree.observe_node(uid, name("root"), w, None);
        let found = tree.find_within(uid, &[name("nonexistent")]);
        assert!(found.is_empty());
    }

    // ------------------------------------------------------------------
    // insert_child
    // ------------------------------------------------------------------

    #[test]
    fn test_insert_child() {
        let tree = WidgetTree::default();
        let parent_uid = WidgetUid::new();
        let child_uid = WidgetUid::new();
        let parent = make_widget(parent_uid, vec![]);
        let child = make_widget(child_uid, vec![]);

        tree.observe_node(parent_uid, name("parent"), parent.clone(), None);
        tree.insert_child(parent_uid, name("child"), child.clone());
        stabilize_graph_cache(&tree);

        let found = tree.find_within(parent_uid, &[name("child")]);
        assert!(!found.is_empty());
        assert_eq!(found.widget_uid(), child_uid);
    }

    // ------------------------------------------------------------------
    // Deep tree
    // ------------------------------------------------------------------

    #[test]
    fn test_deep_tree_path_lookup() {
        let tree = WidgetTree::default();
        let uids: Vec<WidgetUid> = (0..5).map(|_| WidgetUid::new()).collect();
        let names_list = ["a", "b", "c", "d", "e"];

        // Build chain: a -> b -> c -> d -> e
        let widgets: Vec<WidgetRef> = uids.iter().map(|&uid| make_widget(uid, vec![])).collect();

        tree.observe_node(uids[0], name(names_list[0]), widgets[0].clone(), None);
        for i in 1..5 {
            tree.observe_node(
                uids[i],
                name(names_list[i]),
                widgets[i].clone(),
                Some(uids[i - 1]),
            );
        }
        stabilize_graph_cache(&tree);

        // Should find "e" from root
        let found = tree.find_within(uids[0], &[name("e")]);
        assert_eq!(found.widget_uid(), uids[4]);

        // Path verification: a.c.e
        let found = tree.find_within(uids[0], &[name("a"), name("c"), name("e")]);
        assert_eq!(found.widget_uid(), uids[4]);

        // path_to
        let path = tree.path_to(uids[4]);
        assert_eq!(path.len(), 5);
        assert_eq!(path[0], name("a"));
        assert_eq!(path[4], name("e"));
    }

    // ------------------------------------------------------------------
    // refresh_from_borrowed
    // ------------------------------------------------------------------

    #[test]
    fn test_refresh_from_borrowed_discovers_children() {
        let tree = WidgetTree::default();
        let parent_uid = WidgetUid::new();
        let child_uid = WidgetUid::new();
        let child = make_widget(child_uid, vec![]);
        let parent = make_widget(parent_uid, vec![(name("child"), child.clone())]);

        tree.observe_node(parent_uid, name("parent"), parent.clone(), None);
        tree.refresh_from_borrowed(parent_uid, |visit| {
            visit(name("child"), child.clone());
        });

        let found = tree.find_within(parent_uid, &[name("child")]);
        assert!(!found.is_empty());
        assert_eq!(found.widget_uid(), child_uid);
    }

    // ------------------------------------------------------------------
    // Property-only patches don't cause full rebuild
    // ------------------------------------------------------------------

    #[test]
    fn test_property_patch_no_structural_rebuild() {
        let tree = WidgetTree::default();
        let root_uid = WidgetUid::new();
        let uid = WidgetUid::new();
        let w = make_widget(uid, vec![]);
        // The parent's own child list is what a refresh reads names from, so
        // it is shared with the test and renamed alongside the observation.
        let children = std::rc::Rc::new(std::cell::RefCell::new(vec![(name("node"), w.clone())]));
        let root = make_dynamic_widget(root_uid, children.clone());
        tree.observe_node(root_uid, name("root"), root.clone(), None);
        tree.observe_node(uid, name("node"), w.clone(), Some(root_uid));
        // A first lookup settles the root's children into the graph; the
        // helper then clears every derived cache but keeps that graph.
        assert!(!tree.find_within(root_uid, &[name("node")]).is_empty());
        stabilize_graph_cache(&tree);

        // Re-observe same node with different name (property change)
        children.borrow_mut()[0].0 = name("renamed");
        tree.observe_node(uid, name("renamed"), w.clone(), Some(root_uid));

        {
            let inner = tree.inner.borrow();
            // structure_dirty should be false (just a name patch)
            assert!(!inner.structure_dirty);
        }

        // Searched from the parent: a search never matches its own root.
        let found = tree.find_within(root_uid, &[name("renamed")]);
        assert!(!found.is_empty());
        assert_eq!(found.widget_uid(), uid);

        // Old name should not find it
        let old = tree.find_within(root_uid, &[name("node")]);
        assert!(old.is_empty());
    }

    // ------------------------------------------------------------------
    // Structural changes do trigger rebuild
    // ------------------------------------------------------------------

    #[test]
    fn test_structural_change_triggers_rebuild() {
        let tree = WidgetTree::default();
        let parent_uid = WidgetUid::new();
        let child1_uid = WidgetUid::new();
        let child2_uid = WidgetUid::new();
        let parent = make_widget(parent_uid, vec![]);
        let child1 = make_widget(child1_uid, vec![]);
        let child2 = make_widget(child2_uid, vec![]);

        tree.observe_node(parent_uid, name("parent"), parent.clone(), None);
        tree.observe_node(child1_uid, name("c1"), child1.clone(), Some(parent_uid));
        stabilize_graph_cache(&tree);

        // Adding new child is structural
        tree.observe_node(child2_uid, name("c2"), child2.clone(), Some(parent_uid));
        {
            let inner = tree.inner.borrow();
            assert!(inner.structure_dirty);
        }

        stabilize_graph_cache(&tree);
        let found = tree.find_within(parent_uid, &[name("c2")]);
        assert!(!found.is_empty());
    }

    // ------------------------------------------------------------------
    // refresh_from_borrowed: stable children don't set structure_dirty
    // ------------------------------------------------------------------

    #[test]
    fn repeated_lookup_reuses_children_and_discovery_storage() {
        let tree = WidgetTree::default();
        let parent_uid = WidgetUid::new();
        let child_uid = WidgetUid::new();
        let child = make_widget(child_uid, vec![]);
        let parent = make_widget(parent_uid, vec![(name("c"), child.clone())]);
        tree.observe_node(parent_uid, name("p"), parent.clone(), None);
        stabilize_graph_cache(&tree);
        let lookup = || tree.find_within_from_borrowed(parent_uid, &[name("c")], |visit| {
            visit(name("c"), child.clone());
        });
        assert_eq!(lookup().widget_uid(), child_uid);
        let (children, discovered, epoch) = {
            let inner = tree.inner.borrow();
            (inner.graph[&parent_uid].children.as_ptr(),
                inner.discovery_buffers.last().unwrap().as_ptr(), inner.path_cache_epoch)
        };
        for _ in 0..10 {
            // Even a dirty hint must not rebuild unchanged children.
            tree.mark_dirty(parent_uid);
            assert_eq!(lookup().widget_uid(), child_uid);
            let inner = tree.inner.borrow();
            assert_eq!(inner.graph[&parent_uid].children.as_ptr(), children);
            assert_eq!(inner.discovery_buffers.last().unwrap().as_ptr(), discovered);
            assert_eq!(inner.path_cache_epoch, epoch);
            assert!(inner.discovery_buffers.iter().all(Vec::is_empty));
        }
    }

    #[test]
    fn nested_lookup_reuses_discovery_storage() {
        let tree = WidgetTree::default();
        let root_uid = WidgetUid::new();
        let parent_uid = WidgetUid::new();
        let child_uid = WidgetUid::new();
        let child = make_widget(child_uid, vec![]);
        let parent = make_widget(parent_uid, vec![(name("c"), child.clone())]);
        let root = make_widget(root_uid, vec![(name("p"), parent.clone())]);
        tree.observe_node(root_uid, name("root"), root.clone(), None);
        let lookup = || tree.find_within_from_borrowed(root_uid, &[name("p")], |visit| {
            visit(name("p"), parent.clone());
            assert_eq!(tree.find_within_from_borrowed(parent_uid, &[name("c")], |visit| {
                visit(name("c"), child.clone());
            }).widget_uid(), child_uid);
        });
        // Settle discovery and both path caches before inspecting their storage.
        for _ in 0..3 {
            assert_eq!(lookup().widget_uid(), parent_uid);
        }
        let buffers = || tree.inner.borrow().discovery_buffers.iter()
            .map(Vec::as_ptr).collect::<Vec<_>>();
        let storage = buffers();
        assert_eq!(storage.len(), 2);
        let epoch = tree.inner.borrow().path_cache_epoch;
        for _ in 0..10 {
            assert_eq!(lookup().widget_uid(), parent_uid);
            assert_eq!(buffers(), storage);
            assert_eq!(tree.inner.borrow().path_cache_epoch, epoch);
        }
    }

    #[test]
    fn test_refresh_stable_children_no_dirty() {
        let tree = WidgetTree::default();
        let parent_uid = WidgetUid::new();
        let child_uid = WidgetUid::new();
        let child = make_widget(child_uid, vec![]);
        let parent = make_widget(parent_uid, vec![(name("c"), child.clone())]);

        tree.observe_node(parent_uid, name("p"), parent.clone(), None);
        stabilize_graph_cache(&tree);

        // First refresh discovers children → structure_dirty
        tree.refresh_from_borrowed(parent_uid, |visit| {
            visit(name("c"), child.clone());
        });
        let _ = tree.find_within(parent_uid, &[name("c")]);

        // Second refresh with same children → no structure_dirty
        tree.refresh_from_borrowed(parent_uid, |visit| {
            visit(name("c"), child.clone());
        });
        {
            let inner = tree.inner.borrow();
            assert!(
                !inner.structure_dirty,
                "structure_dirty should be false when children haven't changed"
            );
        }
    }

    // ------------------------------------------------------------------
    // Self-heal after a subtree is replaced under a cached path
    // ------------------------------------------------------------------

    /// An app looks a label up BEFORE the first draw (cached match), then
    /// the first draw replaces the panel subtree (new WidgetRefs, new uids,
    /// same names). Every later lookup from the root must still find the
    /// label: the tree must heal within the query, not a query later.
    #[test]
    fn test_root_lookup_heals_after_subtree_replaced() {
        let tree = WidgetTree::default();
        let root_uid = WidgetUid::new();
        let panel_uid = WidgetUid::new();
        let panel_children = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let panel = make_dynamic_widget(panel_uid, panel_children.clone());
        let root = make_widget(root_uid, vec![(name("panel"), panel.clone())]);

        // Old subtree: panel -> header -> [fold_button, games_title]
        let build_header = || {
            let button = make_widget(WidgetUid::new(), vec![]);
            let title = make_widget(WidgetUid::new(), vec![]);
            make_widget(
                WidgetUid::new(),
                vec![(name("fold_button"), button), (name("games_title"), title)],
            )
        };
        panel_children
            .borrow_mut()
            .push((name("header"), build_header()));
        tree.observe_node(root_uid, name("root"), root.clone(), None);
        tree.refresh_from_borrowed(root_uid, |visit| root.children(visit));
        let found = tree.find_within(root_uid, &[name("games_title")]);
        assert!(!found.is_empty(), "pre-draw lookup");
        drop(found);

        // First draw: the panel's header is rebuilt (new refs + uids).
        panel_children.borrow_mut().clear();
        panel_children
            .borrow_mut()
            .push((name("header"), build_header()));

        // Each later lookup goes through WidgetRef::widget → refresh root
        // from its borrowed children, then find. All of them must succeed.
        for attempt in 0..3 {
            tree.refresh_from_borrowed(root_uid, |visit| root.children(visit));
            let found = tree.find_within(root_uid, &[name("games_title")]);
            assert!(
                !found.is_empty(),
                "lookup {attempt} after the subtree was replaced"
            );
            let sibling = tree.find_within(root_uid, &[name("fold_button")]);
            assert!(!sibling.is_empty(), "sibling lookup {attempt}");
        }
    }

    /// A FoldHeader reports its header View's children as its OWN (the
    /// `#[find]` flattening), and every event it does
    /// `self.header.widget(cx, ids!(fold_button))` — a lookup anchored at a
    /// ref the tree has no node for. That anchored lookup must not steal the
    /// children from their real parent: root lookups come next.
    #[test]
    fn test_lookup_anchored_at_flattened_ref_keeps_real_parent() {
        let tree = WidgetTree::default();
        let root_uid = WidgetUid::new();
        let fold_uid = WidgetUid::new();
        let header_uid = WidgetUid::new();
        let button_uid = WidgetUid::new();
        let title_uid = WidgetUid::new();

        let button = make_widget(button_uid, vec![]);
        let title = make_widget(title_uid, vec![]);
        let header = make_widget(
            header_uid,
            vec![(name("fold_button"), button.clone()), (name("games_title"), title.clone())],
        );
        // The fold's children() flattens the header: same pairs, no header node.
        let fold = make_widget(
            fold_uid,
            vec![(name("fold_button"), button.clone()), (name("games_title"), title.clone())],
        );
        let root = make_widget(root_uid, vec![(name("games_fold"), fold.clone())]);

        tree.observe_node(root_uid, name("root"), root.clone(), None);
        tree.refresh_from_borrowed(root_uid, |visit| root.children(visit));
        assert!(!tree.find_within(root_uid, &[name("games_title")]).is_empty());

        // FoldHeader::handle_event: lookup anchored at the header ref.
        for _ in 0..3 {
            tree.refresh_from_borrowed(header_uid, |visit| header.children(visit));
            let found = tree.find_within(header_uid, &[name("fold_button")]);
            assert_eq!(found.widget_uid(), button_uid, "anchored lookup finds the button");

            tree.refresh_from_borrowed(root_uid, |visit| root.children(visit));
            let found = tree.find_within(root_uid, &[name("games_title")]);
            assert_eq!(found.widget_uid(), title_uid, "root lookup still reaches the title");
        }
    }

    // ------------------------------------------------------------------
    // find_flood
    // ------------------------------------------------------------------

    #[test]
    fn test_find_flood_expands_outward() {
        let tree = WidgetTree::default();
        // Build: root -> [left, right]
        // left -> [target]
        // Search from right should flood up to root then into left and find target.
        let root_uid = WidgetUid::new();
        let left_uid = WidgetUid::new();
        let right_uid = WidgetUid::new();
        let target_uid = WidgetUid::new();

        let target = make_widget(target_uid, vec![]);
        let left = make_widget(left_uid, vec![(name("target"), target.clone())]);
        let right = make_widget(right_uid, vec![]);
        let root = make_widget(
            root_uid,
            vec![(name("left"), left.clone()), (name("right"), right.clone())],
        );

        tree.observe_node(root_uid, name("root"), root.clone(), None);
        tree.observe_node(left_uid, name("left"), left.clone(), Some(root_uid));
        tree.observe_node(right_uid, name("right"), right.clone(), Some(root_uid));
        tree.observe_node(target_uid, name("target"), target.clone(), Some(left_uid));

        let found = tree.find_flood(right_uid, &[name("target")]);
        assert!(!found.is_empty());
        assert_eq!(found.widget_uid(), target_uid);
    }

    #[test]
    fn test_find_flood_syncs_dirty_origin_under_skipped_root_scan() {
        let tree = WidgetTree::default();

        let root_uid = WidgetUid::new();
        let portal_uid = WidgetUid::new();
        let item_uid = WidgetUid::new();
        let splash_uid = WidgetUid::new();
        let display_uid = WidgetUid::new();
        let button_uid = WidgetUid::new();

        let display = make_widget(display_uid, vec![]);
        let button = make_widget(button_uid, vec![]);
        let splash_children = std::rc::Rc::new(std::cell::RefCell::new(vec![
            (name("display"), display.clone()),
            (name("button"), button.clone()),
        ]));
        let splash = make_dynamic_widget(splash_uid, splash_children);
        let item = make_widget(item_uid, vec![(name("splash"), splash.clone())]);
        let portal = make_widget_skip(portal_uid, vec![(name("item"), item.clone())]);
        let root = make_widget(root_uid, vec![(name("portal"), portal.clone())]);

        tree.observe_node(root_uid, name("root"), root.clone(), None);
        tree.observe_node(portal_uid, name("portal"), portal.clone(), Some(root_uid));
        tree.observe_node(item_uid, name("item"), item.clone(), Some(portal_uid));
        tree.observe_node(splash_uid, name("splash"), splash.clone(), Some(item_uid));
        stabilize_graph_cache(&tree);

        // This mirrors a hotloaded Splash subtree inside a PortalList item:
        // the list itself is skipped during root scans, while the callback
        // target button exists in the live widget but not yet in the tree cache.
        tree.mark_dirty(splash_uid);

        let found = tree.find_flood(button_uid, &[name("display")]);
        assert_eq!(found.widget_uid(), display_uid);
    }

    // ------------------------------------------------------------------
    // find_all_within
    // ------------------------------------------------------------------

    #[test]
    fn test_find_all_within_multiple_matches() {
        let tree = WidgetTree::default();
        let root_uid = WidgetUid::new();
        let c1_uid = WidgetUid::new();
        let c2_uid = WidgetUid::new();
        let c3_uid = WidgetUid::new();

        let c1 = make_widget(c1_uid, vec![]);
        let c2 = make_widget(c2_uid, vec![]);
        let c3 = make_widget(c3_uid, vec![]);
        let root = make_widget(root_uid, vec![]);

        tree.observe_node(root_uid, name("root"), root.clone(), None);
        tree.observe_node(c1_uid, name("item"), c1.clone(), Some(root_uid));
        tree.observe_node(c2_uid, name("item"), c2.clone(), Some(root_uid));
        tree.observe_node(c3_uid, name("other"), c3.clone(), Some(root_uid));
        stabilize_graph_cache(&tree);

        let results = tree.find_all_within(root_uid, &[name("item")]);
        // c1 and c2 have the same name but c2 replaces c1 (same-name dedup in observe_node)
        // Actually, observe_node replaces same-name children under same parent.
        // So only c2 should remain. Let's verify.
        assert!(results.len() >= 1);
    }

    // ------------------------------------------------------------------
    // scope
    // ------------------------------------------------------------------

    #[test]
    fn test_lookup_clashes_are_reported_once() {
        let tree = WidgetTree::default();
        let mut keep_alive = Vec::new();
        let mut observe = |label: &str, parent, scope| {
            let uid = WidgetUid::new();
            let widget = if scope { make_widget_skip(uid, vec![]) } else { make_widget(uid, vec![]) };
            tree.observe_node(uid, LiveId::from_str_with_lut(label).unwrap(), widget.clone(), parent);
            keep_alive.push(widget);
            uid
        };
        let outer = observe("outer", None, false);
        let root = observe("root", Some(outer), false);
        let a = observe("a", Some(root), false);
        let first = observe("caption", Some(a), false);
        let b = observe("b", Some(root), false);
        let second = observe("caption", Some(b), false);
        let scope = observe("scope", Some(root), true);
        observe("caption", Some(scope), false);
        stabilize_graph_cache(&tree);

        let path = [name("caption")];
        let warm_lookup = || {
            let before = tree.stats();
            let uid = tree.find_within(root, &path).widget_uid();
            let after = tree.stats();
            (uid, after.lookups - before.lookups, after.walk_nodes - before.walk_nodes)
        };
        tree.find_within(root, &path);
        let unchecked = warm_lookup();
        assert_eq!(unchecked.0, first, "the first caption in walk order must win");
        tree.check_lookup_clashes(None);
        assert_eq!(warm_lookup(), unchecked, "checking must preserve the warm result and lookup counters");
        let lines = tree.lookup_clashes();
        assert_eq!(lines, [format!(
            "lookup clash: ids!(caption) from outer.root matches 2: outer.root.a.caption (uid {}), outer.root.b.caption (uid {})",
            first.0, second.0
        )], "the report must name both visible captions in order and exclude the scoped caption");

        tree.find_within(root, &path);
        tree.find_within(outer, &path);
        assert_eq!(tree.find_within(root, &[name("a"), name("caption")]).widget_uid(), first,
            "the longer path must select just the first caption");
        assert_eq!(tree.lookup_clashes(), lines, "repeated, overlapping, and unique lookups must add no reports");
    }

    #[test]
    fn test_scope_skips_subtree() {
        let tree = WidgetTree::default();
        let root_uid = WidgetUid::new();
        let skip_uid = WidgetUid::new();
        let hidden_uid = WidgetUid::new();

        let hidden = make_widget(hidden_uid, vec![]);
        let skip_node = make_widget_skip(skip_uid, vec![(name("hidden"), hidden.clone())]);
        let root = make_widget(root_uid, vec![]);

        tree.observe_node(root_uid, name("root"), root.clone(), None);
        tree.observe_node(skip_uid, name("skip"), skip_node.clone(), Some(root_uid));
        tree.observe_node(hidden_uid, name("hidden"), hidden.clone(), Some(skip_uid));
        stabilize_graph_cache(&tree);

        // Searching from root, "hidden" is under a scope node
        let found = tree.find_within(root_uid, &[name("hidden")]);
        assert!(found.is_empty(), "hidden widget should be skipped");

        // But searching directly from skip_uid finds it (scope on root of search is ignored)
        let found = tree.find_within(skip_uid, &[name("hidden")]);
        assert!(!found.is_empty());
    }

    #[test]
    fn test_path_enters_a_scope_by_naming_it() {
        let tree = WidgetTree::default();
        let root_uid = WidgetUid::new();
        let skip_uid = WidgetUid::new();
        let hidden_uid = WidgetUid::new();
        let late_uid = WidgetUid::new();

        let hidden = make_widget(hidden_uid, vec![]);
        let skip_node = make_widget_skip(skip_uid, vec![(name("hidden"), hidden.clone())]);
        let root = make_widget(root_uid, vec![]);

        tree.observe_node(root_uid, name("root"), root.clone(), None);
        tree.observe_node(skip_uid, name("skip"), skip_node.clone(), Some(root_uid));
        tree.observe_node(hidden_uid, name("hidden"), hidden.clone(), Some(skip_uid));
        stabilize_graph_cache(&tree);

        let path = [name("skip"), name("hidden")];
        assert!(tree.find_within(root_uid, &[name("hidden")]).is_empty());
        for _ in 0..2 {
            assert_eq!(tree.find_within(root_uid, &path).widget_uid(), hidden_uid);
            assert_eq!(tree.find_all_within(root_uid, &path).len(), 1);
        }
        // warm: the outer root answers from its cache, the scope from its own
        let walked = tree.stats().walk_nodes;
        assert_eq!(tree.find_within(root_uid, &path).widget_uid(), hidden_uid);
        assert_eq!(tree.stats().walk_nodes, walked, "a warm scoped lookup must not walk");
        assert_eq!(tree.find_flood(root_uid, &path).widget_uid(), hidden_uid);
        assert_eq!(tree.find_all_flood(root_uid, &path).len(), 1);
        assert!(tree.find_within(root_uid, &[name("other"), name("hidden")]).is_empty());
        assert_eq!(tree.scope_path(hidden_uid), vec![name("skip"), name("hidden")]);

        // a second match appearing inside the scope after the lookup was warm is seen
        assert!(tree.find_within(root_uid, &[name("skip"), name("late")]).is_empty());
        let late = make_widget(late_uid, vec![]);
        tree.insert_child(skip_uid, name("late"), late.clone());
        assert!(tree.find_within(root_uid, &[name("skip"), name("late")]).widget_uid() == late_uid);
        assert_eq!(tree.find_within(root_uid, &path).widget_uid(), hidden_uid);
        let walked = tree.stats().walk_nodes;
        assert!(tree.find_within(root_uid, &[name("skip"), name("late")]).widget_uid() == late_uid);
        assert_eq!(tree.find_within(root_uid, &path).widget_uid(), hidden_uid);
        assert_eq!(tree.stats().walk_nodes, walked);
    }

    #[test]
    fn test_global_including_skipped_finds_unique_widget_under_skipped_subtree() {
        let tree = WidgetTree::default();
        let root_uid = WidgetUid::new();
        let skip_uid = WidgetUid::new();
        let hidden_uid = WidgetUid::new();

        let hidden = make_widget(hidden_uid, vec![]);
        let skip_node = make_widget_skip(skip_uid, vec![(name("hidden"), hidden.clone())]);
        let root = make_widget(root_uid, vec![(name("skip"), skip_node.clone())]);

        tree.observe_node(root_uid, name("root"), root.clone(), None);
        tree.observe_node(skip_uid, name("skip"), skip_node.clone(), Some(root_uid));
        tree.observe_node(hidden_uid, name("hidden"), hidden.clone(), Some(skip_uid));
        stabilize_graph_cache(&tree);

        assert!(tree.find_within(root_uid, &[name("hidden")]).is_empty());

        let matches = tree.find_all_anywhere_including_skipped(&[name("hidden")]);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].widget_uid(), hidden_uid);
    }

    // ------------------------------------------------------------------
    // Stress: wide tree
    // ------------------------------------------------------------------

    #[test]
    fn test_wide_tree_1000_children() {
        let tree = WidgetTree::default();
        let root_uid = WidgetUid::new();
        let root = make_widget(root_uid, vec![]);
        tree.observe_node(root_uid, name("root"), root.clone(), None);

        let mut child_uids = Vec::new();
        let mut keep_alive = Vec::new();
        for i in 0..1000 {
            let uid = WidgetUid::new();
            // Use unique names to avoid same-name replacement
            let n = LiveId(i as u64 + 1000);
            let w = make_widget(uid, vec![]);
            keep_alive.push(w.clone());
            tree.insert_child(root_uid, n, w);
            child_uids.push((uid, n));
        }
        stabilize_graph_cache(&tree);

        // Lookup last child
        let (last_uid, last_name) = child_uids.last().unwrap();
        let found = tree.find_within(root_uid, &[*last_name]);
        assert!(!found.is_empty());
        assert_eq!(found.widget_uid(), *last_uid);
    }

    // ------------------------------------------------------------------
    // Stress: repeated refresh_from_borrowed (the hot path)
    // ------------------------------------------------------------------

    // ------------------------------------------------------------------
    // Stress: deep tree (avoid stack overflow with iterative builder)
    // ------------------------------------------------------------------

    #[test]
    fn test_deep_tree_500_levels() {
        let tree = WidgetTree::default();
        let mut uids = Vec::new();
        let mut widgets = Vec::new();

        for _ in 0..500 {
            let uid = WidgetUid::new();
            uids.push(uid);
            widgets.push(make_widget(uid, vec![]));
        }

        tree.observe_node(uids[0], name("n"), widgets[0].clone(), None);
        for i in 1..500 {
            tree.observe_node(uids[i], name("n"), widgets[i].clone(), Some(uids[i - 1]));
        }
        stabilize_graph_cache(&tree);

        // Find deepest node
        let found = tree.widget(uids[499]);
        assert!(!found.is_empty());
        assert_eq!(found.widget_uid(), uids[499]);

        // Path should be 500 deep
        let path = tree.path_to(uids[499]);
        assert_eq!(path.len(), 500);
    }

    // ------------------------------------------------------------------
    // Node removal
    // ------------------------------------------------------------------

    #[test]
    fn test_remove_subtree_on_parent_change() {
        let tree = WidgetTree::default();
        let root_uid = WidgetUid::new();
        let parent1_uid = WidgetUid::new();
        let parent2_uid = WidgetUid::new();
        let child_uid = WidgetUid::new();

        let child = make_widget(child_uid, vec![]);
        let p1 = make_widget(parent1_uid, vec![]);
        let p2 = make_widget(parent2_uid, vec![]);
        let root = make_widget(root_uid, vec![]);

        tree.observe_node(root_uid, name("root"), root.clone(), None);
        tree.observe_node(parent1_uid, name("p1"), p1.clone(), Some(root_uid));
        tree.observe_node(parent2_uid, name("p2"), p2.clone(), Some(root_uid));
        tree.observe_node(child_uid, name("child"), child.clone(), Some(parent1_uid));
        stabilize_graph_cache(&tree);

        // Child is under p1
        let found = tree.find_within(parent1_uid, &[name("child")]);
        assert!(!found.is_empty());

        // Move child to p2
        tree.observe_node(child_uid, name("child"), child, Some(parent2_uid));
        stabilize_graph_cache(&tree);

        // Now it's under p2
        let found = tree.find_within(parent2_uid, &[name("child")]);
        assert!(!found.is_empty());
        assert_eq!(found.widget_uid(), child_uid);
    }

    // ------------------------------------------------------------------
    // Stress: interleaved insert + query (cache thrashing)
    // ------------------------------------------------------------------

    #[test]
    fn test_interleaved_insert_query() {
        let tree = WidgetTree::default();
        let root_uid = WidgetUid::new();
        let root = make_widget(root_uid, vec![]);
        tree.observe_node(root_uid, name("root"), root.clone(), None);
        stabilize_graph_cache(&tree);

        let mut keep_alive = Vec::new();
        for i in 0..500 {
            let uid = WidgetUid::new();
            let n = LiveId(i as u64 + 5000);
            let w = make_widget(uid, vec![]);
            keep_alive.push(w.clone());
            tree.insert_child(root_uid, n, w);

            // Query after every insert
            let found = tree.find_within(root_uid, &[n]);
            assert!(
                !found.is_empty(),
                "should find child {} right after insert",
                i
            );
            assert_eq!(found.widget_uid(), uid);
        }
    }

    // ------------------------------------------------------------------
    // Stress: alternating structural + property changes
    // ------------------------------------------------------------------

    #[test]
    fn test_alternating_structural_and_property_changes() {
        let tree = WidgetTree::default();
        let root_uid = WidgetUid::new();
        let root = make_widget(root_uid, vec![]);
        tree.observe_node(root_uid, name("root"), root.clone(), None);

        let mut child_uids = Vec::new();
        // Build initial tree of 50 children
        for i in 0..50 {
            let uid = WidgetUid::new();
            let n = LiveId(i as u64 + 200);
            let w = make_widget(uid, vec![]);
            tree.insert_child(root_uid, n, w.clone());
            child_uids.push((uid, n, w));
        }
        // Sync
        let _ = tree.is_empty();

        for round in 0..100 {
            if round % 3 == 0 {
                // Structural: add a new child
                let uid = WidgetUid::new();
                let n = LiveId(round as u64 + 10000);
                let w = make_widget(uid, vec![]);
                tree.insert_child(root_uid, n, w.clone());
                child_uids.push((uid, n, w));
            } else {
                // Property: re-observe existing child with same parent (should patch)
                let idx = round % child_uids.len();
                let (uid, _, ref w) = child_uids[idx];
                let new_name = LiveId(round as u64 + 20000);
                tree.observe_node(uid, new_name, w.clone(), Some(root_uid));
                child_uids[idx].1 = new_name;
            }
            // Query something each round to force sync
            let idx = round % child_uids.len();
            let (expected_uid, n, _) = &child_uids[idx];
            let found = tree.find_within(root_uid, &[*n]);
            if !found.is_empty() {
                assert_eq!(found.widget_uid(), *expected_uid);
            }
        }
    }

    // ------------------------------------------------------------------
    // Empty tree edge cases
    // ------------------------------------------------------------------

    #[test]
    fn test_empty_tree_operations() {
        let tree = WidgetTree::default();
        assert!(tree.is_empty());
        let found = tree.find_within(WidgetUid(0), &[name("anything")]);
        assert!(found.is_empty());
        let found = tree.find_flood(WidgetUid(0), &[name("anything")]);
        assert!(found.is_empty());
        let path = tree.path_to(WidgetUid(999));
        assert!(path.is_empty());
    }

    #[test]
    fn test_zero_uid_ignored() {
        let tree = WidgetTree::default();
        let w = make_widget(WidgetUid(0), vec![]);
        tree.observe_node(WidgetUid(0), name("x"), w, None);
        assert!(tree.is_empty());
    }

    // ------------------------------------------------------------------
    // Stress: build + tear down + rebuild cycle
    // ------------------------------------------------------------------

    #[test]
    fn test_build_teardown_rebuild_cycle() {
        let tree = WidgetTree::default();
        let root_uid = WidgetUid::new();
        let root = make_widget(root_uid, vec![]);

        for cycle in 0..10 {
            tree.set_root_widget(root.clone());

            // Add children
            let mut children = Vec::new();
            let mut keep_alive = Vec::new();
            for i in 0..100 {
                let uid = WidgetUid::new();
                let n = LiveId((cycle * 1000 + i) as u64 + 50000);
                let w = make_widget(uid, vec![]);
                keep_alive.push(w.clone());
                tree.insert_child(root_uid, n, w);
                children.push((uid, n));
            }
            stabilize_graph_cache(&tree);

            // Verify all findable
            for (uid, n) in &children {
                let found = tree.find_within(root_uid, &[*n]);
                assert!(!found.is_empty(), "cycle {} should find child", cycle);
                assert_eq!(found.widget_uid(), *uid);
            }

            // Remove via refresh with empty children
            tree.refresh_from_borrowed(root_uid, |_visit| {
                // No children reported → old ones get removed
            });
            stabilize_graph_cache(&tree);
        }
    }

    // ------------------------------------------------------------------
    // Widget lookup by UID
    // ------------------------------------------------------------------

    #[test]
    fn test_widget_uid_lookup() {
        let tree = WidgetTree::default();
        let uid1 = WidgetUid::new();
        let uid2 = WidgetUid::new();
        let w1 = make_widget(uid1, vec![]);
        let w2 = make_widget(uid2, vec![]);
        tree.observe_node(uid1, name("a"), w1.clone(), None);
        tree.observe_node(uid2, name("b"), w2.clone(), Some(uid1));
        stabilize_graph_cache(&tree);

        let found = tree.widget(uid2);
        assert!(!found.is_empty());
        assert_eq!(found.widget_uid(), uid2);

        let not_found = tree.widget(WidgetUid(999999));
        assert!(not_found.is_empty());
    }

    // ------------------------------------------------------------------
    // Stress: rapid fire queries after single build
    // ------------------------------------------------------------------

    #[test]
    fn test_rapid_fire_queries() {
        let tree = WidgetTree::default();
        let root_uid = WidgetUid::new();
        let root = make_widget(root_uid, vec![]);
        tree.observe_node(root_uid, name("root"), root.clone(), None);

        let mut child_data = Vec::new();
        let mut keep_alive = Vec::new();
        for i in 0..200 {
            let uid = WidgetUid::new();
            let n = LiveId(i as u64 + 30000);
            let w = make_widget(uid, vec![]);
            keep_alive.push(w.clone());
            tree.insert_child(root_uid, n, w);
            child_data.push((uid, n));
        }
        stabilize_graph_cache(&tree);

        // 10000 queries with no mutations → should never rebuild
        for i in 0..10000 {
            let idx = i % child_data.len();
            let (uid, n) = &child_data[idx];
            let found = tree.find_within(root_uid, &[*n]);
            assert!(!found.is_empty());
            assert_eq!(found.widget_uid(), *uid);
        }

        // Confirm no rebuild happened
        {
            let inner = tree.inner.borrow();
            assert!(!inner.structure_dirty);
            assert!(inner.dirty.is_empty());
        }
    }

    // ------------------------------------------------------------------
    // seed_from_widget
    // ------------------------------------------------------------------

    #[test]
    fn test_seed_from_widget() {
        let tree = WidgetTree::default();
        let uid = WidgetUid::new();
        let w = make_widget(uid, vec![]);
        tree.seed_from_widget(w.clone());
        let found = tree.widget(uid);
        assert!(!found.is_empty());
    }

    // ------------------------------------------------------------------
    // mark_dirty + sync
    // ------------------------------------------------------------------

    #[test]
    fn test_mark_dirty_triggers_child_rediscovery() {
        let tree = WidgetTree::default();
        let parent_uid = WidgetUid::new();
        let child_uid = WidgetUid::new();
        let child = make_widget(child_uid, vec![]);
        let parent = make_widget(parent_uid, vec![(name("c"), child.clone())]);

        tree.observe_node(parent_uid, name("p"), parent.clone(), None);
        // Don't manually add child, let sync discover it
        tree.mark_dirty(parent_uid);
        // Sync should try to call children() on parent via refresh_node_children
        // The parent widget reports child, so child should appear
        let _ = tree.is_empty(); // triggers sync
        let found = tree.find_within(parent_uid, &[name("c")]);
        assert!(!found.is_empty());
    }

    // ------------------------------------------------------------------
    // find_all_flood
    // ------------------------------------------------------------------

    #[test]
    fn test_find_all_flood() {
        let tree = WidgetTree::default();
        let root_uid = WidgetUid::new();
        let a_uid = WidgetUid::new();
        let b_uid = WidgetUid::new();

        let a = make_widget(a_uid, vec![]);
        let b = make_widget(b_uid, vec![]);
        let root = make_widget(root_uid, vec![]);

        tree.observe_node(root_uid, name("root"), root.clone(), None);
        tree.observe_node(a_uid, name("item"), a.clone(), Some(root_uid));
        tree.observe_node(b_uid, name("item"), b.clone(), Some(root_uid));
        stabilize_graph_cache(&tree);

        // Same-name dedup may occur, but find_all_flood should return whatever exists
        let results = tree.find_all_flood(root_uid, &[name("item")]);
        assert!(!results.is_empty());
    }

    #[test]
    fn test_query_populates_only_portal_item_branch_without_dense_rebuild() {
        let tree = WidgetTree::default();

        let root_uid = WidgetUid::new();
        let old_item_uid = WidgetUid::new();
        let new_item_uid = WidgetUid::new();
        let target_uid = WidgetUid::new();

        let old_item = make_widget(old_item_uid, vec![]);
        let new_item = make_widget(new_item_uid, vec![]);
        let root = make_widget(
            root_uid,
            vec![
                (name("old_item"), old_item.clone()),
                (name("new_item"), new_item.clone()),
            ],
        );
        let target = make_widget(target_uid, vec![]);

        tree.observe_node(root_uid, name("root"), root, None);
        tree.observe_node(old_item_uid, name("old_item"), old_item, Some(root_uid));
        tree.observe_node(
            new_item_uid,
            name("new_item"),
            new_item.clone(),
            Some(root_uid),
        );

        // Baseline: clear prior global dirty state from initial graph seeding.
        {
            let mut inner = tree.inner.borrow_mut();
            inner.dirty.clear();
            inner.structure_dirty = false;
            inner.uid_map.clear();
            inner.names.clear();
            inner.nodes.clear();
            inner.subtree_end.clear();
            inner.scope.clear();
            inner.path_cache.clear();
        }

        // Query from only the new portal item; this should only populate that branch.
        let found = tree.find_within_from_borrowed(new_item_uid, &[name("target")], |visit| {
            visit(name("target"), target.clone());
        });
        assert!(!found.is_empty());
        assert_eq!(found.widget_uid(), target_uid);

        let inner = tree.inner.borrow();
        let root_children = inner
            .graph
            .get(&root_uid)
            .map(|node| node.children.clone())
            .unwrap_or_default();
        let old_children = inner
            .graph
            .get(&old_item_uid)
            .map(|node| node.children.clone())
            .unwrap_or_default();
        let new_children = inner
            .graph
            .get(&new_item_uid)
            .map(|node| node.children.clone())
            .unwrap_or_default();

        assert!(root_children.iter().any(|uid| *uid == old_item_uid));
        assert!(root_children.iter().any(|uid| *uid == new_item_uid));
        assert!(
            old_children.is_empty(),
            "unqueried sibling branch should stay untouched"
        );
        assert_eq!(new_children, vec![target_uid]);
        assert!(
            !inner.dirty.contains(&root_uid),
            "root should not be marked dirty by branch-local query"
        );
        assert!(
            !inner.dirty.contains(&old_item_uid),
            "sibling branch should not be marked dirty"
        );
        assert!(
            !inner.structure_dirty,
            "branch-local query should not set global structure_dirty"
        );

        // No global dense rebuild should happen on this query path.
        assert!(inner.uid_map.is_empty());
        assert!(inner.names.is_empty());
        assert!(inner.nodes.is_empty());
        assert!(inner.subtree_end.is_empty());
        assert!(inner.scope.is_empty());
    }

    #[test]
    fn test_stale_weakref_cache_item_is_evicted_then_rebuilt_from_parent_query() {
        let tree = WidgetTree::default();
        let parent_uid = WidgetUid::new();
        let stale_uid = WidgetUid::new();

        let parent = make_widget(parent_uid, vec![]);
        tree.observe_node(parent_uid, name("parent"), parent, None);

        // Insert a child by value only; weakref will become stale immediately.
        tree.insert_child(parent_uid, name("tmp"), make_widget(stale_uid, vec![]));

        // Lookup should evict stale cache item.
        let first = tree.find_within(parent_uid, &[name("tmp")]);
        assert!(first.is_empty());
        {
            let inner = tree.inner.borrow();
            let parent_children = inner
                .graph
                .get(&parent_uid)
                .map(|node| node.children.clone())
                .unwrap_or_default();
            assert!(
                !parent_children.iter().any(|uid| *uid == stale_uid),
                "stale child uid should be removed from parent cache"
            );
        }

        // Parent query with live children should repopulate that exact cache entry.
        let stable_child = make_widget(stale_uid, vec![]);
        let rebuilt = tree.find_within_from_borrowed(parent_uid, &[name("tmp")], |visit| {
            visit(name("tmp"), stable_child.clone());
        });
        assert!(!rebuilt.is_empty());
        assert_eq!(rebuilt.widget_uid(), stale_uid);
    }

    /// The per-frame law: repeating the SAME lookups on an unchanged tree
    /// must not walk it again — neither the ones that find something nor
    /// the ones that do not. A miss that re-walks is the expensive case,
    /// because a UI's per-frame sync probes controls that live on other
    /// pages hundreds of times a second, and each of those probes used to
    /// cost a visit to every node under the entrypoint.
    #[test]
    fn repeated_lookups_on_an_unchanged_tree_walk_nothing() {
        let tree = WidgetTree::default();
        let root_uid = WidgetUid::new();
        let a_uid = WidgetUid::new();
        let b_uid = WidgetUid::new();

        let b = make_widget(b_uid, vec![]);
        let a_children =
            std::rc::Rc::new(std::cell::RefCell::new(vec![(name("b"), b.clone())]));
        let a = make_dynamic_widget(a_uid, a_children.clone());
        let root_children =
            std::rc::Rc::new(std::cell::RefCell::new(vec![(name("a"), a.clone())]));
        let root = make_dynamic_widget(root_uid, root_children.clone());
        tree.observe_node(root_uid, name("root"), root.clone(), None);
        stabilize_graph_cache(&tree);

        let hit = [name("b")];
        let miss = [name("nowhere")];

        // Every `ui.widget(cx, ids!(..))` re-reports the entrypoint's live
        // children first (`refresh_from_borrowed`) — the shape a per-frame
        // sync actually has. Use it, not the bare finder.
        let look = |path: &[LiveId]| {
            tree.find_within_from_borrowed(root_uid, path, |visit| {
                for (child_name, child) in root_children.borrow().iter() {
                    visit(*child_name, child.clone());
                }
            })
        };

        // Cold: both answers have to be derived by walking, and the graph
        // is still learning the tree's shape as it goes (a walk that
        // discovers nodes does not cache its own result — see the epoch
        // guard), so give it a few rounds to settle.
        for _ in 0..3 {
            assert_eq!(look(&hit).widget_uid(), b_uid);
            assert!(look(&miss).is_empty());
        }
        let cold = tree.stats();
        assert!(cold.walk_nodes > 0, "a cold lookup derives its answer by walking");

        // Warm: the same two lookups, frame after frame, tree unchanged.
        for _ in 0..50 {
            assert_eq!(look(&hit).widget_uid(), b_uid);
            assert!(look(&miss).is_empty());
        }
        let warm = tree.stats();
        assert_eq!(warm.lookups, cold.lookups + 100);
        assert_eq!(
            warm.walk_nodes, cold.walk_nodes,
            "a warm lookup must not visit a single node"
        );
        assert_eq!(
            warm.cache_misses, cold.cache_misses,
            "neither the hit nor the MISS may fall out of the cache"
        );

        // A real structural change is still seen — a cached MISS must never
        // outlive the node it was missing.
        let c_uid = WidgetUid::new();
        let c = make_widget(c_uid, vec![]);
        a_children.borrow_mut().push((name("nowhere"), c.clone()));
        tree.mark_dirty(a_uid);
        assert_eq!(look(&miss).widget_uid(), c_uid);
        // ...and once the graph has settled again the new answer is cached
        // just the same, so the steady state is still walk-free.
        for _ in 0..3 {
            assert_eq!(look(&miss).widget_uid(), c_uid);
        }
        let before = tree.stats().walk_nodes;
        for _ in 0..10 {
            assert_eq!(look(&miss).widget_uid(), c_uid);
        }
        assert_eq!(tree.stats().walk_nodes, before);
    }

    /// The barrier law: a skip-search node hides its descendants from every
    /// search rooted above it, so churn below one (a recycling list's rows,
    /// frame after frame) must not invalidate lookups rooted above it. This
    /// is the difference between an app scrolling a list at 120 fps and the
    /// same app re-walking its whole tree for every `ids!()` probe on every
    /// frame of that scroll.
    #[test]
    fn churn_below_a_scope_list_leaves_root_lookups_warm() {
        let tree = WidgetTree::default();
        let root_uid = WidgetUid::new();
        let send_uid = WidgetUid::new();
        let list_uid = WidgetUid::new();

        let send = make_widget(send_uid, vec![]);
        let rows = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let list = make_dynamic_widget_skip(list_uid, rows.clone());
        let root_children = std::rc::Rc::new(std::cell::RefCell::new(vec![
            (name("send"), send.clone()),
            (name("list"), list.clone()),
        ]));
        let root = make_dynamic_widget(root_uid, root_children.clone());
        tree.observe_node(root_uid, name("root"), root.clone(), None);
        stabilize_graph_cache(&tree);

        let hit = [name("send")];
        let miss = [name("elsewhere")];
        let look = |path: &[LiveId]| {
            tree.find_within_from_borrowed(root_uid, path, |visit| {
                for (child_name, child) in root_children.borrow().iter() {
                    visit(*child_name, child.clone());
                }
            })
        };
        for _ in 0..3 {
            assert_eq!(look(&hit).widget_uid(), send_uid);
            assert!(look(&miss).is_empty());
        }
        let warm = tree.stats();

        // Scroll: every round replaces the list's rows (fresh uids, shifted
        // numeric names — exactly what PortalList recycling does).
        for round in 0..50u64 {
            let fresh: Vec<(LiveId, WidgetRef)> = (0..4)
                .map(|i| (LiveId(round * 4 + i + 1), make_widget(WidgetUid::new(), vec![])))
                .collect();
            *rows.borrow_mut() = fresh;
            tree.mark_dirty(list_uid);
            assert_eq!(look(&hit).widget_uid(), send_uid);
            assert!(look(&miss).is_empty());
        }
        let churned = tree.stats();
        assert_eq!(
            churned.walk_nodes, warm.walk_nodes,
            "row churn below the skip barrier must not force a single re-walk above it"
        );
        assert_eq!(
            churned.cache_misses, warm.cache_misses,
            "the root-level hit and MISS must both survive the churn"
        );
    }

    /// Rows a list drops leave the graph, along with their subtrees and cached lookups.
    ///
    /// Otherwise they'd pile up all session. A pooled row is still alive, so it stays.
    #[test]
    fn rows_dropped_by_a_list_leave_the_graph() {
        let tree = WidgetTree::default();
        let root_uid = WidgetUid::new();
        let list_uid = WidgetUid::new();
        let rows = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let list = make_dynamic_widget_skip(list_uid, rows.clone());
        let root = make_widget(root_uid, vec![(name("list"), list.clone())]);
        tree.observe_node(root_uid, name("root"), root.clone(), None);
        tree.sync_dirty();

        let make_row = || {
            make_widget(WidgetUid::new(), vec![(name("label"), make_widget(WidgetUid::new(), vec![]))])
        };
        let pooled = make_row();

        // Scroll: every round inserts fresh rows the way PortalList does and
        // drops the previous ones. The pooled row is only shown in the first round.
        for round in 0..50u64 {
            let mut fresh: Vec<(LiveId, WidgetRef)> =
                (0..4).map(|i| (LiveId(round * 4 + i + 1), make_row())).collect();
            if round == 0 {
                fresh.push((LiveId(1000), pooled.clone()));
            }
            for (id, row) in &fresh {
                tree.insert_child(list_uid, *id, row.clone());
            }
            let first_row = fresh[0].1.widget_uid();
            *rows.borrow_mut() = fresh;
            tree.mark_dirty(list_uid);
            // A lookup anchored at a row caches its answer under that row.
            assert!(!tree.find_within(first_row, &[name("label")]).is_empty());
        }

        let inner = tree.inner.borrow();
        assert!(inner.graph.contains_key(&pooled.widget_uid()), "a pooled row stays known");
        assert_eq!(
            inner.graph.len(),
            2 + 4 * 2 + 2,
            "only the root, the list, the live rows and the pooled row (each with its label) are left"
        );
        assert!(
            inner.path_cache.keys().all(|uid| {
                inner.graph.get(uid).is_some_and(|node| node.widget.upgrade().is_some())
            }),
            "no cached lookups rooted at dropped rows"
        );
    }

    /// A dropped row stays while something in it is held, since lookups can still start there.
    #[test]
    fn a_dropped_row_stays_while_something_in_it_is_held() {
        let tree = WidgetTree::default();
        let root_uid = WidgetUid::new();
        let list_uid = WidgetUid::new();
        let rows = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let list = make_dynamic_widget_skip(list_uid, rows.clone());
        let root = make_widget(root_uid, vec![(name("list"), list.clone())]);
        tree.observe_node(root_uid, name("root"), root.clone(), None);
        tree.sync_dirty();

        let label_uid = WidgetUid::new();
        let label = make_widget(label_uid, vec![]);
        let content = make_widget(WidgetUid::new(), vec![(name("label"), label)]);
        let row = make_widget(WidgetUid::new(), vec![(name("content"), content.clone())]);
        tree.insert_child(list_uid, LiveId(1), row.clone());
        *rows.borrow_mut() = vec![(LiveId(1), row.clone())];
        tree.mark_dirty(list_uid);
        assert_eq!(tree.find_within(row.widget_uid(), &[name("label")]).widget_uid(), label_uid);

        // The list drops the row, but the app still holds its content.
        drop(row);
        rows.borrow_mut().clear();
        tree.mark_dirty(list_uid);
        assert_eq!(tree.find_within(content.widget_uid(), &[name("label")]).widget_uid(), label_uid);
        assert_eq!(tree.widget(content.widget_uid()).widget_uid(), content.widget_uid());
    }

    /// Placeholders for widgets that are gone get swept out.
    ///
    /// A widget nothing reports as a child (like one made from a template) gets a placeholder
    /// when a lookup starts at it.
    #[test]
    fn placeholders_for_dropped_widgets_get_swept() {
        let tree = WidgetTree::default();
        let root_uid = WidgetUid::new();
        let root = make_widget(root_uid, vec![]);
        tree.observe_node(root_uid, name("root"), root.clone(), None);
        tree.sync_dirty();

        // A widget that's still held keeps its placeholder (and working lookups) the whole time.
        let label_uid = WidgetUid::new();
        let held = make_widget(WidgetUid::new(), vec![(name("label"), make_widget(label_uid, vec![]))]);
        tree.refresh_from_borrowed(held.widget_uid(), |visit| held.children(visit));
        for round in 0..500 {
            let avatar = make_widget(WidgetUid::new(), vec![(name("image"), make_widget(WidgetUid::new(), vec![]))]);
            tree.refresh_from_borrowed(avatar.widget_uid(), |visit| avatar.children(visit));
            assert!(!tree.find_within(avatar.widget_uid(), &[name("image")]).is_empty());
            if round % 50 == 0 {
                assert!(tree.inner.borrow().graph.contains_key(&held.widget_uid()), "round {round}");
                tree.refresh_from_borrowed(held.widget_uid(), |visit| held.children(visit));
                assert_eq!(tree.find_within(held.widget_uid(), &[name("label")]).widget_uid(), label_uid);
            }
        }
        let inner = tree.inner.borrow();
        let placeholders = inner.graph.values().filter(|node| node.placeholder).count();
        assert!(placeholders <= MIN_PLACEHOLDER_ROOTS_TO_SWEEP, "{placeholders} placeholders left");
        assert!(inner.graph.contains_key(&held.widget_uid()));
    }

    /// The placeholder for a FoldHeader's header survives sweeps until the FoldHeader is gone.
    ///
    /// A FoldHeader reports its header's children as its own, so a lookup starting at the header
    /// makes a placeholder for the header.
    #[test]
    fn placeholders_for_flattened_refs_stay_while_their_widget_does() {
        let tree = WidgetTree::default();
        let root_children = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let root = make_dynamic_widget(WidgetUid::new(), root_children.clone());
        let mut headers = Vec::new();
        for i in 0..2 * MIN_PLACEHOLDER_ROOTS_TO_SWEEP {
            let button = make_widget(WidgetUid::new(), vec![]);
            headers.push(make_widget(WidgetUid::new(), vec![(name("fold_button"), button.clone())]));
            let fold = make_widget(WidgetUid::new(), vec![(name("fold_button"), button)]);
            root_children.borrow_mut().push((LiveId(i as u64 + 1), fold));
        }
        tree.observe_node(root.widget_uid(), name("root"), root.clone(), None);
        tree.refresh_from_borrowed(root.widget_uid(), |visit| root.children(visit));
        assert!(!tree.find_within(root.widget_uid(), &[name("fold_button")]).is_empty());

        // What FoldHeader::handle_event does on every Actions event.
        let look_up_buttons = |headers: &[WidgetRef]| {
            for header in headers {
                tree.refresh_from_borrowed(header.widget_uid(), |visit| header.children(visit));
                assert!(!tree.find_within(header.widget_uid(), &[name("fold_button")]).is_empty());
            }
        };
        look_up_buttons(&headers);
        let misses = tree.stats().cache_misses;
        look_up_buttons(&headers);
        assert_eq!(tree.stats().cache_misses, misses, "warm lookups shouldn't miss");

        let header_uids: Vec<_> = headers.iter().map(|header| header.widget_uid()).collect();
        drop(headers);
        root_children.borrow_mut().clear();
        tree.refresh_from_borrowed(root.widget_uid(), |visit| root.children(visit));
        for _ in 0..2 * MIN_PLACEHOLDER_ROOTS_TO_SWEEP {
            let avatar = make_widget(WidgetUid::new(), vec![(name("image"), make_widget(WidgetUid::new(), vec![]))]);
            tree.refresh_from_borrowed(avatar.widget_uid(), |visit| avatar.children(visit));
        }
        let inner = tree.inner.borrow();
        assert!(header_uids.iter().all(|uid| !inner.graph.contains_key(uid)));
    }

    /// A child unlinked while it's alive (like a pooled row) stays, but goes once it's dead.
    ///
    /// Here it dies when the list it was pooled in goes away.
    #[test]
    fn children_unlinked_while_alive_go_once_they_die() {
        let tree = WidgetTree::default();
        let root_uid = WidgetUid::new();
        let root_kids = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let root = make_dynamic_widget(root_uid, root_kids.clone());
        let list_uid = WidgetUid::new();
        let rows = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let list = make_dynamic_widget_skip(list_uid, rows.clone());
        root_kids.borrow_mut().push((name("list"), list.clone()));
        tree.observe_node(root_uid, name("root"), root.clone(), None);
        tree.refresh_from_borrowed(root_uid, |visit| root.children(visit));
        tree.sync_dirty();

        let mut pool = Vec::new();
        for i in 0..20u64 {
            let row = make_widget(WidgetUid::new(), vec![(name("label"), make_widget(WidgetUid::new(), vec![]))]);
            tree.insert_child(list_uid, LiveId(i + 1), row.clone());
            pool.push(row);
        }
        *rows.borrow_mut() = pool.iter().enumerate().map(|(i, row)| (LiveId(i as u64 + 1), row.clone())).collect();
        tree.mark_dirty(list_uid);
        // Sync the dirty nodes via a lookup, which (unlike `sync_dirty()`) keeps pooled rows.
        let _ = tree.find_within(root_uid, &[name("nothing")]);
        // Only 2 rows stay in use, and the rest sit in the list's pool, still alive.
        rows.borrow_mut().truncate(2);
        tree.mark_dirty(list_uid);
        let _ = tree.find_within(root_uid, &[name("nothing")]);
        assert!(pool.iter().all(|row| tree.inner.borrow().graph.contains_key(&row.widget_uid())));

        // Then the list goes away, pool and all.
        root_kids.borrow_mut().clear();
        drop(list);
        rows.borrow_mut().clear();
        drop(pool);
        tree.mark_dirty(root_uid);
        let _ = tree.find_within(root_uid, &[name("nothing")]);
        let inner = tree.inner.borrow();
        let dead = inner.graph.values().filter(|node| !node.placeholder && node.widget.upgrade().is_none()).count();
        assert_eq!(dead, 0, "{dead} dead nodes left behind");
    }

    /// A child swapped out while it's alive goes once it's dead, even under a placeholder.
    ///
    /// Here the parent is a widget nothing reports as a child, so the old child goes
    /// when that widget's placeholder gets swept.
    #[test]
    fn a_swapped_out_child_goes_once_it_dies() {
        let tree = WidgetTree::default();
        let root_uid = WidgetUid::new();
        let root = make_widget(root_uid, vec![]);
        tree.observe_node(root_uid, name("root"), root.clone(), None);
        tree.sync_dirty();

        let kids = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let swapper = make_dynamic_widget(WidgetUid::new(), kids.clone());
        let old_child = make_widget(WidgetUid::new(), vec![]);
        *kids.borrow_mut() = vec![(name("child"), old_child.clone())];
        tree.refresh_from_borrowed(swapper.widget_uid(), |visit| swapper.children(visit));
        let new_child = make_widget(WidgetUid::new(), vec![]);
        *kids.borrow_mut() = vec![(name("child"), new_child.clone())];
        tree.refresh_from_borrowed(swapper.widget_uid(), |visit| swapper.children(visit));
        let old_uid = old_child.widget_uid();
        assert!(tree.inner.borrow().graph.contains_key(&old_uid));

        // Then drop it all, and make enough throwaway placeholders to trigger a sweep.
        drop((old_child, new_child, swapper));
        kids.borrow_mut().clear();
        for _ in 0..2 * MIN_PLACEHOLDER_ROOTS_TO_SWEEP {
            let avatar = make_widget(WidgetUid::new(), vec![(name("image"), make_widget(WidgetUid::new(), vec![]))]);
            tree.refresh_from_borrowed(avatar.widget_uid(), |visit| avatar.children(visit));
        }
        assert!(!tree.inner.borrow().graph.contains_key(&old_uid));
    }

    /// A child that was detached while alive and then inserted again is just linked, not detached too.
    #[test]
    fn a_detached_child_inserted_again_is_only_linked() {
        let tree = WidgetTree::default();
        let kids = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let parent = make_dynamic_widget(WidgetUid::new(), kids.clone());
        let parent_uid = parent.widget_uid();
        tree.observe_node(parent_uid, name("root"), parent.clone(), None);
        let child = make_widget(WidgetUid::new(), vec![]);
        *kids.borrow_mut() = vec![(name("child"), child.clone())];
        tree.refresh_from_borrowed(parent_uid, |visit| parent.children(visit));
        // The parent stops reporting the child while it's still alive, so it gets detached...
        kids.borrow_mut().clear();
        tree.refresh_from_borrowed(parent_uid, |visit| parent.children(visit));
        assert_eq!(tree.inner.borrow().detached.get(&parent_uid), Some(&vec![child.widget_uid()]));
        // ...until it gets inserted again.
        tree.insert_child(parent_uid, name("child"), child.clone());
        tree.refresh_from_borrowed(parent_uid, |visit| parent.children(visit));
        let inner = tree.inner.borrow();
        assert!(inner.graph[&parent_uid].children.contains(&child.widget_uid()));
        assert_eq!(inner.detached.get(&parent_uid), None);
    }

    /// The tree's root stays put, even if it's a placeholder whose widget is gone.
    #[test]
    fn the_root_never_gets_swept() {
        let tree = WidgetTree::default();
        let first = make_widget(WidgetUid::new(), vec![(name("image"), make_widget(WidgetUid::new(), vec![]))]);
        let first_uid = first.widget_uid();
        tree.refresh_from_borrowed(first_uid, |visit| first.children(visit));
        drop(first);
        for _ in 0..200 {
            let avatar = make_widget(WidgetUid::new(), vec![(name("image"), make_widget(WidgetUid::new(), vec![]))]);
            tree.refresh_from_borrowed(avatar.widget_uid(), |visit| avatar.children(visit));
        }
        let inner = tree.inner.borrow();
        assert_eq!(inner.root_uid, first_uid);
        assert!(inner.graph.contains_key(&first_uid));
    }

    /// The barrier stops ABOVE the list, never at it: a lookup rooted at
    /// the skip-search node itself descends into its children (the root
    /// frame ignores the flag), so it must keep seeing the churn.
    #[test]
    fn lookup_rooted_at_the_skip_list_sees_its_churn() {
        let tree = WidgetTree::default();
        let root_uid = WidgetUid::new();
        let list_uid = WidgetUid::new();

        let row_uid = WidgetUid::new();
        let rows = std::rc::Rc::new(std::cell::RefCell::new(vec![(
            name("row_a"),
            make_widget(row_uid, vec![]),
        )]));
        let list = make_dynamic_widget_skip(list_uid, rows.clone());
        let root = make_widget(root_uid, vec![(name("list"), list.clone())]);
        tree.observe_node(root_uid, name("root"), root.clone(), None);
        tree.sync_dirty();

        assert_eq!(
            tree.find_within(list_uid, &[name("row_a")]).widget_uid(),
            row_uid
        );

        let row_b_uid = WidgetUid::new();
        *rows.borrow_mut() = vec![(name("row_b"), make_widget(row_b_uid, vec![]))];
        tree.mark_dirty(list_uid);

        assert!(tree.find_within(list_uid, &[name("row_a")]).is_empty());
        assert_eq!(
            tree.find_within(list_uid, &[name("row_b")]).widget_uid(),
            row_b_uid
        );
    }

    /// A change to the barrier NODE ITSELF (here: its name) is visible from
    /// above — the barrier applies to its descendants, never to it.
    #[test]
    fn renaming_the_barrier_node_invalidates_above_it() {
        let tree = WidgetTree::default();
        let root_uid = WidgetUid::new();
        let list_uid = WidgetUid::new();

        let rows = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let list = make_dynamic_widget_skip(list_uid, rows.clone());
        let root_children =
            std::rc::Rc::new(std::cell::RefCell::new(vec![(name("list"), list.clone())]));
        let root = make_dynamic_widget(root_uid, root_children.clone());
        tree.observe_node(root_uid, name("root"), root.clone(), None);
        tree.sync_dirty();

        // Warm both answers.
        assert_eq!(
            tree.find_within(root_uid, &[name("list")]).widget_uid(),
            list_uid
        );
        assert!(tree.find_within(root_uid, &[name("list2")]).is_empty());

        root_children.borrow_mut()[0].0 = name("list2");
        tree.mark_dirty(root_uid);

        assert!(tree.find_within(root_uid, &[name("list")]).is_empty());
        assert_eq!(
            tree.find_within(root_uid, &[name("list2")]).widget_uid(),
            list_uid
        );
    }

    /// Reordering same-named children changes which one `find_within`
    /// returns; the reorder happens above any barrier here, so the cached
    /// first-match must not survive it.
    #[test]
    fn reorder_above_the_barrier_still_invalidates() {
        let tree = WidgetTree::default();
        let root_uid = WidgetUid::new();
        let first_uid = WidgetUid::new();
        let second_uid = WidgetUid::new();

        let first = make_widget(first_uid, vec![]);
        let second = make_widget(second_uid, vec![]);
        let root_children = std::rc::Rc::new(std::cell::RefCell::new(vec![
            (name("dup"), first.clone()),
            (name("dup"), second.clone()),
        ]));
        let root = make_dynamic_widget(root_uid, root_children.clone());
        tree.observe_node(root_uid, name("root"), root.clone(), None);
        tree.sync_dirty();

        assert_eq!(
            tree.find_within(root_uid, &[name("dup")]).widget_uid(),
            first_uid
        );

        root_children.borrow_mut().swap(0, 1);
        tree.mark_dirty(root_uid);

        assert_eq!(
            tree.find_within(root_uid, &[name("dup")]).widget_uid(),
            second_uid
        );
    }

    /// The verification clamp: leading segments may match ancestors up to
    /// and including the search root, never above it. An entry rooted at R
    /// therefore depends only on R's subtree (plus R's own name), which is
    /// what makes subtree-scoped invalidation exact.
    #[test]
    fn leading_segments_never_match_above_the_search_root() {
        let tree = WidgetTree::default();
        let root_uid = WidgetUid::new();
        let mid_uid = WidgetUid::new();
        let target_uid = WidgetUid::new();

        let target = make_widget(target_uid, vec![]);
        let mid = make_widget(mid_uid, vec![(name("target"), target.clone())]);
        let root = make_widget(root_uid, vec![(name("mid"), mid.clone())]);
        tree.observe_node(root_uid, name("root"), root.clone(), None);
        tree.sync_dirty();

        // The root's own name may serve as the outermost segment...
        assert_eq!(
            tree.find_within(mid_uid, &[name("mid"), name("target")])
                .widget_uid(),
            target_uid
        );
        // ...but a segment naming a node ABOVE the search root must not.
        assert!(tree
            .find_within(mid_uid, &[name("root"), name("target")])
            .is_empty());
        // From the real root the full path still resolves.
        assert_eq!(
            tree.find_within(root_uid, &[name("mid"), name("target")])
                .widget_uid(),
            target_uid
        );
    }

    #[test]
    fn test_cached_path_stale_item_is_dropped_then_requeried() {
        let tree = WidgetTree::default();
        let parent_uid = WidgetUid::new();
        let child_uid = WidgetUid::new();

        let parent = make_widget(parent_uid, vec![]);
        tree.observe_node(parent_uid, name("parent"), parent.clone(), None);
        stabilize_graph_cache(&tree);

        let path = [name("tmp")];

        // Populate cache with a live child.
        let first_child = make_widget(child_uid, vec![]);
        let first = tree.find_within_from_borrowed(parent_uid, &path, |visit| {
            visit(name("tmp"), first_child.clone());
        });
        assert!(!first.is_empty());
        assert_eq!(first.widget_uid(), child_uid);
        drop(first);
        drop(first_child);

        // Cached weakref is stale now; the query drops that item, re-runs
        // the tree search, and caches the (now empty) answer — a MISS is a
        // real answer, and re-deriving it costs a whole-tree walk.
        let second = tree.find_within(parent_uid, &path);
        assert!(second.is_empty());
        {
            let inner = tree.inner.borrow();
            let entry = cached_path_entry(&inner, parent_uid, &path)
                .expect("the miss itself is cached");
            assert!(
                entry.matches.is_empty(),
                "the stale item must be gone from the cached match list"
            );
        }

        // Re-query with a live child repopulates the same cache key.
        let rebuilt_child = make_widget(child_uid, vec![]);
        let rebuilt = tree.find_within_from_borrowed(parent_uid, &path, |visit| {
            visit(name("tmp"), rebuilt_child.clone());
        });
        assert!(!rebuilt.is_empty());
        assert_eq!(rebuilt.widget_uid(), child_uid);
        {
            let inner = tree.inner.borrow();
            let entry = cached_path_entry(&inner, parent_uid, &path)
                .expect("expected path cache entry after rebuild");
            assert_eq!(entry.matches.len(), 1);
            assert_eq!(entry.matches[0].uid, child_uid);
        }
    }

    #[test]
    fn test_cached_miss_does_not_block_future_branch_growth_from_same_root() {
        let tree = WidgetTree::default();
        let root_uid = WidgetUid::new();
        let branch_uid = WidgetUid::new();
        let leaf_uid = WidgetUid::new();

        let branch = make_widget(branch_uid, vec![]);
        let root = make_widget(root_uid, vec![(name("branch"), branch.clone())]);

        tree.observe_node(root_uid, name("root"), root, None);
        tree.observe_node(branch_uid, name("branch"), branch.clone(), Some(root_uid));
        stabilize_graph_cache(&tree);

        // First query misses because branch has no leaf yet.
        let path = [name("branch"), name("leaf")];
        let first = tree.find_within(root_uid, &path);
        assert!(first.is_empty());
        {
            let inner = tree.inner.borrow();
            assert!(
                cached_path_entry(&inner, root_uid, &path).is_none(),
                "misses must not stick in cache without upward invalidation"
            );
        }

        // Populate only that branch and query again from the same root.
        let leaf = make_widget(leaf_uid, vec![]);
        let second = tree.find_within_from_borrowed(root_uid, &path, |visit| {
            visit(name("branch"), branch.clone());
        });
        assert!(
            second.is_empty(),
            "root refresh alone should not invent deep leaf"
        );

        let _ = tree.find_within_from_borrowed(branch_uid, &[name("leaf")], |visit| {
            visit(name("leaf"), leaf.clone());
        });
        let third = tree.find_within(root_uid, &path);
        assert!(!third.is_empty());
        assert_eq!(third.widget_uid(), leaf_uid);
    }

    #[test]
    fn test_cached_path_refreshes_when_parent_widget_changes() {
        let tree = WidgetTree::default();
        let root_uid = WidgetUid::new();
        let old_uid = WidgetUid::new();
        let new_uid = WidgetUid::new();

        let old_child = make_widget(old_uid, vec![]);
        let root_v1 = make_widget(root_uid, vec![(name("running_button"), old_child.clone())]);
        let mut keep_alive = vec![old_child.clone(), root_v1.clone()];

        tree.observe_node(root_uid, name("root"), root_v1.clone(), None);
        let first = tree.find_within(root_uid, &[name("running_button")]);
        assert_eq!(first.widget_uid(), old_uid);

        let new_child = make_widget(new_uid, vec![]);
        let root_v2 = make_widget(root_uid, vec![(name("running_button"), new_child.clone())]);
        keep_alive.push(new_child.clone());
        keep_alive.push(root_v2.clone());
        tree.observe_node(root_uid, name("root"), root_v2.clone(), None);

        let second = tree.find_within(root_uid, &[name("running_button")]);
        assert_eq!(
            second.widget_uid(),
            new_uid,
            "cached lookup must refresh after parent widget instance changes"
        );
    }

    #[test]
    fn test_mark_dirty_invalidates_ancestor_path_cache() {
        let tree = WidgetTree::default();

        let root_uid = WidgetUid::new();
        let content_uid = WidgetUid::new();
        let old_label_uid = WidgetUid::new();
        let new_label_uid = WidgetUid::new();

        let old_label = make_widget(old_label_uid, vec![]);
        let new_label = make_widget(new_label_uid, vec![]);

        let content_children = std::rc::Rc::new(std::cell::RefCell::new(vec![(
            name("name_label"),
            old_label.clone(),
        )]));
        let content = make_dynamic_widget(content_uid, content_children.clone());

        let root_children = std::rc::Rc::new(std::cell::RefCell::new(vec![(
            name("content"),
            content.clone(),
        )]));
        let root = make_dynamic_widget(root_uid, root_children.clone());

        tree.observe_node(root_uid, name("root"), root.clone(), None);
        stabilize_graph_cache(&tree);

        let path = [name("content"), name("name_label")];
        let first = tree.find_within_from_borrowed(root_uid, &path, |visit| {
            for (child_name, child) in root_children.borrow().iter() {
                visit(*child_name, child.clone());
            }
        });
        assert_eq!(first.widget_uid(), old_label_uid);

        *content_children.borrow_mut() = vec![(name("name_label"), new_label.clone())];
        tree.mark_dirty(content_uid);

        let second = tree.find_within_from_borrowed(root_uid, &path, |visit| {
            for (child_name, child) in root_children.borrow().iter() {
                visit(*child_name, child.clone());
            }
        });
        assert_eq!(
            second.widget_uid(),
            new_label_uid,
            "dirty descendant must invalidate cached ancestor path hits"
        );
    }

    #[test]
    fn test_widget_ref_lookup_skips_zero_uid_siblings_in_borrowed_refresh() {
        let mut cx = Cx::new(Box::new(|_, _| {}));

        let root_uid = WidgetUid::new();
        let item_uid = WidgetUid::new();
        let content_uid = WidgetUid::new();
        let label_uid = WidgetUid::new();

        let zero_uid_sibling = make_widget(WidgetUid(0), vec![]);
        let label = make_widget(label_uid, vec![]);
        let content = make_widget(content_uid, vec![(name("name_label"), label.clone())]);
        let item = make_widget(
            item_uid,
            vec![
                (name("tree_lines"), zero_uid_sibling),
                (name("content"), content.clone()),
            ],
        );
        let root = make_widget(root_uid, vec![(name("item"), item.clone())]);
        set_ui_root(&mut cx, &root);

        let path = [name("content"), name("name_label")];
        let direct = item.child_by_path(&path);
        let helper = item.widget(&cx, &path);

        assert_eq!(direct.widget_uid(), label_uid);
        assert_eq!(
            helper.widget_uid(),
            label_uid,
            "borrowed refresh should skip zero-uid siblings instead of aborting the whole branch"
        );
    }

    #[test]
    fn test_widget_ref_helper_tracks_dynamic_nested_child_like_child_by_path() {
        let mut cx = Cx::new(Box::new(|_, _| {}));

        let root_uid = WidgetUid::new();
        let item_uid = WidgetUid::new();
        let content_uid = WidgetUid::new();
        let old_label_uid = WidgetUid::new();
        let new_label_uid = WidgetUid::new();

        let old_label = make_widget(old_label_uid, vec![]);
        let new_label = make_widget(new_label_uid, vec![]);

        let content_children = std::rc::Rc::new(std::cell::RefCell::new(vec![(
            name("name_label"),
            old_label.clone(),
        )]));
        let content = make_dynamic_widget(content_uid, content_children.clone());

        let item_children = std::rc::Rc::new(std::cell::RefCell::new(vec![(
            name("content"),
            content.clone(),
        )]));
        let item = make_dynamic_widget(item_uid, item_children);

        let root = make_widget(root_uid, vec![(name("item"), item.clone())]);
        set_ui_root(&mut cx, &root);

        let path = [name("content"), name("name_label")];
        let first_helper = item.widget(&cx, &path);
        let first_direct = item.child_by_path(&path);
        assert_eq!(first_helper.widget_uid(), old_label_uid);
        assert_eq!(first_direct.widget_uid(), old_label_uid);

        *content_children.borrow_mut() = vec![(name("name_label"), new_label.clone())];
        cx.widget_tree_mark_dirty(content_uid);

        let second_helper = item.widget(&cx, &path);
        let second_direct = item.child_by_path(&path);
        assert_eq!(second_direct.widget_uid(), new_label_uid);
        assert_eq!(
            second_helper.widget_uid(),
            new_label_uid,
            "WidgetRef::widget should refresh the same dynamic branch that child_by_path sees"
        );
    }

    // The former snapshot tests now exercise the one semantic tree and its parts.
    fn semantic_parts(count: usize, hidden: bool) -> a11y_tree::mirror::Tree {
        use a11y_tree::{Node, Role, States};
        let mut builder = makepad_platform::a11y::CxA11y::default();
        builder.set_consumers(a11y_tree::consumer::TEST);
        builder.begin_frame();
        let token = builder.begin_node(1, None);
        builder.begin_window(WindowId(0, 1));
        for i in 0..count {
            builder.set_part(token, i as u64, None, Node { role: Role::MenuItem, name: format!("Item {i}"), value: i.to_string(), states: if i % 2 == 0 { States::SELECTED } else { States::empty() }, bounds: a11y_tree::Rect { x: i as f32, y: 20.0, w: 60.0, h: 24.0 }, ..Default::default() }, Area::Empty, || WidgetUid::new().0);
        }
        builder.end_node(token, Node { role: Role::Window, states: if hidden { States::HIDDEN } else { States::empty() }, ..Default::default() }, Area::Empty);
        builder.end_window();
        let mut tree = a11y_tree::mirror::Tree::default();
        builder.finish_frame(Area::Empty, |_| None, |_| None, |_| None, |_, bytes| { tree.apply(a11y_tree::wire::decode_update(&bytes).unwrap()); });
        tree
    }

    #[test]
    fn semantics_reports_the_parts_a_widget_draws() {
        let tree = semantic_parts(3, false);
        assert_eq!(tree.nodes.len(), 4);
        for i in 0..3 {
            let node = &tree.nodes[&a11y_tree::NodeId::part(1, i + 1)];
            assert_eq!(node.name, format!("Item {i}"));
            assert_eq!(node.value, i.to_string());
            assert_eq!(node.states.contains(a11y_tree::States::SELECTED), i % 2 == 0);
            assert_eq!((node.bounds.x, node.bounds.w), (i as f32, 60.0));
        }
    }

    #[test]
    fn a_widget_not_drawn_this_frame_reports_no_parts() {
        assert_eq!(semantic_parts(0, false).nodes.len(), 1);
    }

    #[test]
    fn semantic_parts_take_their_window_and_visibility_from_the_widget() {
        assert!(semantic_parts(3, true).nodes.is_empty());
        let tree = semantic_parts(3, false);
        assert_eq!(tree.nodes[&tree.root].children.len(), 3);
    }

    #[test]
    fn semantics_has_one_state_description_without_downcasts() {
        let mut cx = crate::test_cx::checkout_test_cx(crate::script_mod);
        cx.with_vm(|vm| {
            let checkbox = crate::check_box::CheckBox::script_new(vm);
            let mut node = a11y_tree::Node::default();
            checkbox.semantics(vm.cx_mut(), &mut node);
            assert_eq!(node.role, a11y_tree::Role::CheckBox);
            assert_eq!(node.toggle, a11y_tree::Toggle::Off);
            assert!(node.actions.contains(a11y_tree::Actions::TOGGLE));
        });
    }

    #[test]
    fn every_control_describes_itself_without_tree_fallbacks() {
        let mut cx = crate::test_cx::checkout_test_cx(crate::script_mod);
        cx.with_vm(|vm| {
            let button = crate::button::Button::script_new(vm);
            let radio = crate::radio_button::RadioButton::script_new(vm);
            for (widget, role) in [(&button as &dyn crate::widget::Widget, a11y_tree::Role::Button), (&radio, a11y_tree::Role::Radio)] {
                let mut node = a11y_tree::Node::default();
                widget.semantics(vm.cx_mut(), &mut node);
                assert_eq!(node.role, role);
                assert!(node.states.contains(a11y_tree::States::FOCUSABLE));
            }
        });
    }

    #[test]
    fn semantics_text_input_reports_a_value_and_text_info() {
        let mut cx = crate::test_cx::checkout_test_cx(crate::script_mod);
        cx.with_vm(|vm| {
            let mut input = crate::text_input::TextInput::script_new(vm);
            input.set_text(vm.cx_mut(), "é🦀");
            let mut node = a11y_tree::Node::default();
            input.semantics(vm.cx_mut(), &mut node);
            assert_eq!(node.value, "é🦀");
            assert_eq!(node.text.unwrap().content, "é🦀");
        });
    }

    #[test]
    fn semantics_plain_widgets_report_text_only_when_they_have_some() {
        let mut cx = crate::test_cx::checkout_test_cx(crate::script_mod);
        cx.with_vm(|vm| {
            let mut label = crate::label::Label::script_new(vm);
            let mut node = a11y_tree::Node::default();
            label.semantics(vm.cx_mut(), &mut node);
            assert!(node.name.is_empty());
            label.set_text(vm.cx_mut(), "hi");
            label.semantics(vm.cx_mut(), &mut node);
            assert_eq!(node.name, "hi");
        });
    }

    #[test]
    fn semantic_wide_tree_matches_each_declared_part() {
        let tree = semantic_parts(1000, false);
        assert_eq!(tree.nodes.len(), 1001);
        for i in 0..1000 {
            let node = &tree.nodes[&a11y_tree::NodeId::part(1, i + 1)];
            assert_eq!(node.value, i.to_string());
        }
    }

    #[test]
    fn semantic_large_tree_keeps_all_parts() {
        use a11y_tree::{Node, NodeId, Role, States};
        let tree = semantic_parts(20_000, false);
        assert_eq!(tree.nodes.len(), 20_001);
        assert_eq!(tree.nodes[&tree.root].children.len(), 20_000);
        // Several windows, deep nesting, hidden subtrees and recycled rows over redraws.
        // Compare complete records against independently constructed expectations each time.
        let mut builder = makepad_platform::a11y::CxA11y::default();
        builder.set_consumers(a11y_tree::consumer::TEST);
        let mut mirrors = HashMap::<usize, a11y_tree::mirror::Tree>::new();
        for frame in 0..4 {
            builder.begin_frame();
            let mut expected = HashMap::<usize, HashMap<NodeId, Node>>::new();
            for window in 0..3 {
                let uid = 100_000 + window as u64 * 100_000;
                let root = builder.begin_node(uid, None);
                builder.begin_window(WindowId(window, 1));
                let mut nodes = HashMap::new();
                let mut parents = Vec::new();
                for depth in 1..=8 {
                    parents.push(builder.begin_node(uid + depth, None));
                }
                let mut children = Vec::new();
                for row in 0..1000 {
                    let row_id = NodeId::widget(uid + 100 + frame * 1000 + row);
                    let token = builder.begin_node(row_id.uid(), None);
                    let node = Node { id: row_id, role: Role::ListItem, name: format!("row {row}"), value: format!("frame {frame}"), pos_in_set: row as u32 + 1, set_size: 1000, ..Default::default() };
                    builder.end_node(token, node.clone(), Area::Empty);
                    children.push(row_id);
                    if frame != 2 { nodes.insert(row_id, node); }
                }
                for depth in (1..=8).rev() {
                    let hidden = frame == 2 && depth == 8;
                    let node = Node { id: NodeId::widget(uid + depth), role: Role::Group, states: if hidden { States::HIDDEN } else { States::empty() }, children: children.clone(), ..Default::default() };
                    builder.end_node(parents.pop().unwrap(), node.clone(), Area::Empty);
                    children = if hidden { Vec::new() } else { vec![node.id] };
                    if !hidden { nodes.insert(node.id, node); }
                }
                let node = Node { id: NodeId::widget(uid), role: Role::Window, children, ..Default::default() };
                builder.end_node(root, node.clone(), Area::Empty);
                builder.end_window();
                nodes.insert(node.id, node);
                expected.insert(window, nodes);
            }
            builder.finish_frame(Area::Empty, |_| None, |_| None, |_| None, |window, bytes| {
                mirrors.entry(window.0).or_default().apply(a11y_tree::wire::decode_update(&bytes).unwrap());
            });
            for (window, nodes) in expected { assert_eq!(mirrors[&window].nodes, nodes, "window {window}, frame {frame}"); }
        }
    }

