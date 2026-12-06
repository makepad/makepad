    use super::*;
    use crate::{area::RectArea, draw_list::CxDrawListPool};
    use makepad_a11y::{mirror::Tree, TextInfo};

    fn node(role: Role, name: &str) -> Node {
        Node {
            role,
            name: name.into(),
            ..Default::default()
        }
    }
    fn root(b: &mut CxA11y, window: WindowId, uid: u64, list: DrawListId) -> u32 {
        let token = b.begin_node(uid, None);
        b.begin_window(window);
        b.window_draw_list(list);
        token
    }
    fn end_root(b: &mut CxA11y, token: u32) {
        b.end_window();
        b.end_node(token, node(Role::Window, "Test"), Area::Empty);
    }
    fn finish(
        b: &mut CxA11y,
        focus: Area,
        redraw: impl FnMut(DrawListId) -> Option<u64>,
    ) -> Vec<TreeUpdate> {
        finish_shown(b, focus, redraw, |_| None)
    }
    /// [`finish`] with the areas' on-screen bounds (`None`: nothing of it on screen).
    fn finish_shown(
        b: &mut CxA11y,
        focus: Area,
        redraw: impl FnMut(DrawListId) -> Option<u64>,
        bounds: impl FnMut(Area) -> Option<makepad_a11y::Rect>,
    ) -> Vec<TreeUpdate> {
        let mut messages = Vec::new();
        b.finish_frame(
            focus,
            redraw,
            bounds,
            |_| None,
            |w, bytes| messages.push((w, bytes)),
        );
        messages
            .into_iter()
            .map(|(w, bytes)| {
                let update = makepad_a11y::wire::decode_update(&bytes).unwrap();
                b.recycle_bytes(w, bytes);
                update
            })
            .collect()
    }
    fn active() -> CxA11y {
        let mut b = CxA11y::default();
        assert!(b.set_consumers(4));
        b
    }

    #[test]
    fn retired_parts_answer_nothing_and_never_share_an_id() {
        let mut pool = CxDrawListPool::default();
        let list = pool.alloc();
        let window = WindowId(0, 1);
        let root_id = NodeId::widget(1);
        let owner = NodeId::widget(2);
        let child = NodeId::widget(3);
        let mut next_uid = 100;
        let mut alloc = || { next_uid += 1; next_uid };
        let mut draw = |b: &mut CxA11y, window, draw_owner, redraw| {
            b.begin_frame();
            let r = root(b, window, root_id.uid(), list.id());
            b.set_part(r, 1, None, node(Role::Button, "Stable"), Area::Empty, &mut alloc);
            if draw_owner {
                let t = b.begin_node(owner.uid(), Some(list.id()));
                for (key, name) in [(1, "First"), (2, "Second")] {
                    b.set_part(t, key, None, node(Role::Cell, name), Area::Empty, &mut alloc);
                }
                b.set_lookup_part(t, 3, None, node(Role::Cell, "Lookup"), Area::Empty, &mut alloc);

                let c = b.begin_node(child.uid(), Some(list.id()));
                b.end_node(c, node(Role::Button, "Child"), Area::Empty);
                // Model the owner's draw attaching a child widget to its current cell part.
                let tree = b.windows.get_mut(&key(window)).unwrap();
                let cell = tree.records[&owner].parts[&1];
                CxA11y::touch(tree, child, cell, Some(list.id()), b.frame);
                b.end_node(t, node(Role::Grid, "Owner"), Area::Empty);
            }
            end_root(b, r);
            finish(b, Area::Empty, |_| Some(redraw)).pop().expect("a changed window")
        };
        let part_ids = |b: &CxA11y, window| {
            let parts = &b.windows[&key(window)].records[&owner].parts;
            [parts[&1], parts[&2]]
        };

        let mut b = active();
        let mut tree = Tree::new();
        assert!(b.request_lookup(LookupSource::Native(1), "name=Lookup"));
        tree.apply(draw(&mut b, window, true, 1));
        let old = part_ids(&b, window);
        let records = &b.windows[&key(window)].records;
        let sticky = records[&owner].parts[&3];
        let stable = records[&root_id].parts[&1];
        assert_eq!(tree.parent(child), Some(old[0]), "the widget starts under the first cell");
        for (id, key) in [(old[0], 1), (old[1], 2), (sticky, 3)] {
            assert_eq!(b.action_part_key(id), Some(key), "the published part resolves its key");
            assert!(b.node_area(window, id).is_some(), "the published part accepts actions");
        }

        b.retire_parts(owner.uid());
        b.retire_parts(owner.uid());
        let retired = [old[0], old[1], sticky];
        for id in retired {
            assert_eq!(b.action_part_key(id), None, "retirement invalidates the key before a build");
            assert_eq!(b.action_owner(id), id, "the retired ID resolves like an absent ID");
            assert!(b.node_area(window, id).is_none(), "dispatch must refuse a retired ID");
            assert_eq!(b.node_window(id), None, "a retired part has no action window");
        }
        assert!(b.windows[&key(window)].records[&owner].parts.is_empty(), "all retired mappings are gone");
        assert_eq!(b.action_part_key(stable), Some(1), "the other owner's key still resolves");

        // No new lookup generation or list redraw number: both retention rules would keep old parts.
        let update = draw(&mut b, window, true, 1);
        for id in retired {
            assert!(update.removed.contains(&id), "the update removes cached and sticky parts");
            assert!(!update.nodes.iter().any(|n| n.id == id), "the update cannot republish a retired ID");
        }
        tree.apply(update);
        let new = part_ids(&b, window);
        for id in new {
            assert!(!retired.contains(&id) && tree.node(id).is_some(), "a reused key publishes a fresh ID");
        }
        assert!(retired.iter().all(|id| tree.node(*id).is_none()), "the mirror drops every retired part");
        assert_eq!(tree.parent(child), Some(new[0]), "the child is attached to the replacement cell");
        assert!(tree.node(child).is_some(), "the redrawn child is still in the tree");
        assert_eq!(b.windows[&key(window)].records[&root_id].parts[&1], stable, "the other owner keeps its ID");

        tree.apply(draw(&mut b, window, false, 2));
        assert!(!b.windows[&key(window)].records.contains_key(&owner), "the skipped owner was pruned");
        tree.apply(draw(&mut b, window, true, 3));
        let recreated = part_ids(&b, window);
        assert!(recreated.iter().all(|id| !new.contains(id) && !retired.contains(id)), "pruning cannot restart the owner's IDs");

        b.close_window(window);
        let reopened = WindowId(0, 2);
        tree.apply(draw(&mut b, reopened, true, 4));
        let after_close = part_ids(&b, reopened);
        assert!(after_close.iter().all(|id| !recreated.contains(id) && !new.contains(id) && !retired.contains(id)),
            "the new window cannot reuse IDs from the closed window");

        b.part_floor = u32::from(u16::MAX) - 1;
        b.retire_parts(owner.uid());
        assert!(b.request_lookup(LookupSource::Native(2), "name=Lookup"));
        tree.apply(draw(&mut b, reopened, true, 5));
        let [packed, overflow] = part_ids(&b, reopened);
        let lookup_overflow = b.windows[&key(reopened)].records[&owner].parts[&3];
        assert_eq!(packed, NodeId::part(owner.uid(), u16::MAX), "the last packed index is usable");
        assert_ne!(overflow, lookup_overflow, "each overflow allocation gets its own widget ID");
        for (id, key) in [(overflow, 2), (lookup_overflow, 3)] {
            assert_eq!(id.part_index(), 0, "an overflow ID is distinct from every packed part ID");
            assert_eq!(tree.parent(id), Some(owner), "the overflow part is published under its owner");
            assert_eq!(b.action_part_key(id), Some(key), "overflow preserves the action key");
        }

        // Start in the packed range again. A constant list redraw keeps both windows' parts live.
        let mut b = active();
        let window_b = WindowId(1, 1);
        let publish = |b: &mut CxA11y, window, root_uid, part_key| {
            b.begin_frame();
            let r = root(b, window, root_uid, list.id());
            let t = b.begin_node(owner.uid(), Some(list.id()));
            b.set_part(t, part_key, None, node(Role::Cell, "Cell"), Area::Empty, || unreachable!("packed part"));
            b.end_node(t, node(Role::Grid, "Owner"), Area::Empty);
            end_root(b, r);
            let id = b.windows[&key(window)].records[&owner].parts[&part_key];
            assert!(finish(b, Area::Empty, |_| Some(1)).iter().any(|u|
                u.root == NodeId::widget(root_uid) && u.nodes.iter().any(|n| n.id == id)),
                "the drawing window publishes its new part");
            id
        };
        let a1 = publish(&mut b, window, 10, 1);
        let b1 = publish(&mut b, window_b, 11, 1);
        assert_ne!(a1, b1, "the same owner and key in two live windows get distinct IDs");
        let a2 = publish(&mut b, window, 10, 2);
        assert!(![a1, b1].contains(&a2), "a new key in A accounts for B's allocation");
        assert_eq!(b.action_part_key(a1), Some(1), "A's first ID still resolves to key 1");
        assert_eq!(b.node_window(a1), Some(window), "A's first ID still routes to A");
        b.close_window(window);
        let b3 = publish(&mut b, window_b, 11, 3);
        assert!(![a1, b1, a2].contains(&b3), "B cannot reuse any ID after A closes");
    }

    #[test]
    fn lookup_parts_stay_until_replaced_and_resolve_by_stable_key() {
        let mut pool = CxDrawListPool::default();
        let list = pool.alloc();
        let other_list = pool.alloc();
        let mut b = active();
        let mut tree = Tree::new();
        let bounds = makepad_a11y::Rect { x: 12.0, y: 34.0, w: 20.0, h: 10.0 };
        let draw = |b: &mut CxA11y, expected: Option<Option<u64>>, answer: bool, ordinary: bool, redraw| {
            b.begin_frame();
            let r = root(b, WindowId(0, 1), 1, list.id());
            let terms = expected == Some(None);
            assert_eq!(b.lookups_for(r).next().is_some(), terms, "only a terms lookup visits the first root");
            let owner = b.begin_node(2, Some(list.id()));
            assert_eq!(b.lookups_for(owner).next().map(|(_, key)| key), expected, "the owner receives terms, its key, or no lookup");
            if answer {
                let (query, key) = b.lookups_for(owner).next().expect("answers require a pending lookup");
                let part = Node { bounds, actions: Actions::PRESS, ..node(Role::Button, "Item") };
                assert!(key.is_some() || query.matches(&part), "a terms answer matches the complete query");
                b.set_lookup_part(owner, key.unwrap_or(7), None, part, Area::Empty, || unreachable!("a packed part id"));
            }
            if ordinary {
                b.set_part(owner, 8, None, node(Role::Button, "Ordinary"), Area::Empty, || unreachable!("a packed part id"));
            }
            b.end_node(owner, node(Role::Group, "Owner"), Area::Empty);
            let sibling = b.begin_node(3, Some(list.id()));
            assert_eq!(b.lookups_for(sibling).next().is_some(), terms, "a key lookup never visits another owner");
            b.end_node(sibling, node(Role::Group, "Other"), Area::Empty);
            end_root(b, r);
            let other = root(b, WindowId(1, 1), 10, other_list.id());
            assert_eq!(b.lookups_for(other).next().is_some(), terms, "no pending lookup visits no token, including other windows");
            end_root(b, other);
            finish(b, Area::Empty, |_| Some(redraw))
        };
        let apply = |tree: &mut Tree, updates: Vec<TreeUpdate>| {
            for update in updates {
                if update.root == NodeId::widget(1) { tree.apply(update); }
            }
        };
        let acknowledge = |b: &mut CxA11y, seq| {
            assert_eq!(b.take_lookup_done(), seq, "the frame acknowledges exactly its requested lookup, or none");
            assert_eq!(b.take_lookup_done(), 0, "a completed lookup is acknowledged only once per frame");
        };

        assert!(!b.request_lookup(LookupSource::Native(1), "role=button"), "structural filters do not request materialisation");
        apply(&mut tree, draw(&mut b, None, false, true, 1));
        acknowledge(&mut b, 0);
        let ordinary = tree.nodes.values().find(|n| n.name == "Ordinary").expect("ordinary part drawn").id;
        assert!(b.request_lookup(LookupSource::Native(1), "name=Item"), "a named lookup requests every window redraw");
        let updates = draw(&mut b, Some(None), true, false, 2);
        assert_eq!(updates.len(), 1, "only the changed window emits an update");
        assert_eq!(updates[0].root, NodeId::widget(1), "the unchanged window needs no update to acknowledge the lookup");
        acknowledge(&mut b, 1);
        apply(&mut tree, updates);
        let part = tree.nodes.values().find(|n| n.name == "Item").expect("lookup answer is in the tree").id;
        assert!(tree.node(ordinary).is_none(), "ordinary parts retain their existing redraw lifetime");
        assert_eq!(b.action_owner(part), NodeId::widget(2), "lookup actions route to the owning widget");
        assert_eq!(b.action_part_key(part), Some(7), "lookup actions retain the stable part key");

        b.request_full();
        let updates = draw(&mut b, None, false, false, 3);
        acknowledge(&mut b, 0);
        apply(&mut tree, updates);
        assert_eq!(tree.node(part).map(|n| n.bounds), Some(bounds), "sticky parts keep their last bounds across redraws");

        assert!(b.request_lookup(LookupSource::Native(2), "name=Missing"), "a second query requests another frame");
        // The list's cached redraw number is unchanged: lookup expiry must take precedence.
        apply(&mut tree, draw(&mut b, Some(None), false, false, 3));
        assert!(tree.node(part).is_none(), "an empty lookup drops the previous sticky answer");
        acknowledge(&mut b, 2);
        assert_eq!(b.action_part_key(part), None, "the expired part record is removed");

        let query = format!("id={}", part.short());
        assert!(b.request_lookup(LookupSource::Native(3), &query), "an expired id can request its item again");
        assert_eq!(b.lookups.first().and_then(|(_, _, owner)| *owner), Some((NodeId::widget(2), 7)), "the owner's parts table resolves an expired id");
        apply(&mut tree, draw(&mut b, Some(Some(7)), true, false, 4));
        acknowledge(&mut b, 3);
        assert_eq!(tree.nodes.values().find(|n| n.name == "Item").map(|n| n.id), Some(part), "successive lookups keep the same NodeId after expiry");

        assert!(b.request_lookup(LookupSource::Native(4), &query), "a live part id requests a refresh too");
        assert_eq!(b.lookups.first().and_then(|(_, _, owner)| *owner), Some((NodeId::widget(2), 7)), "a live part resolves to its owner and key");
        let updates = draw(&mut b, Some(Some(7)), true, false, 5);
        assert!(updates.is_empty(), "an unchanged lookup needs no tree updates");
        acknowledge(&mut b, 4);
        apply(&mut tree, updates);

        // An overflow id has no packed owner. Seed just its retained allocation, without
        // creating a large collection, to exercise the same expired-record recovery path.
        let overflow = NodeId::widget(99);
        b.windows.get_mut(&key(WindowId(0, 1))).expect("window exists").records
            .get_mut(&NodeId::widget(2)).expect("owner exists").parts.insert(9, overflow);
        assert!(b.request_lookup(LookupSource::Native(5), &format!("id={}", overflow.short())), "an overflow id requests its owner");
        apply(&mut tree, draw(&mut b, Some(Some(9)), true, false, 6));
        acknowledge(&mut b, 5);
        assert!(tree.node(overflow).is_some(), "overflow ids recover through owner tables without reallocating");
        assert!(tree.node(part).is_none(), "a key lookup replaces the previous sticky set");

        // Native and hosted consumers can ask for different items before the same frame.
        assert!(b.request_lookup(LookupSource::Native(6), "name=NativeItem"), "a native lookup joins the next serving frame");
        assert!(b.request_lookup(LookupSource::Host(40), "name=HostedItem"), "a host lookup joins the same serving frame");
        b.begin_frame();
        let r = root(&mut b, WindowId(0, 1), 1, list.id());
        let owner = b.begin_node(2, Some(list.id()));
        assert_eq!(b.lookups_for(owner).count(), 2, "the owner receives both pending lookup queries");
        let items = [(10, node(Role::Button, "NativeItem")), (11, node(Role::Button, "HostedItem"))];
        let mut answers = Vec::new();
        for (query, key) in b.lookups_for(owner) {
            assert_eq!(key, None, "both concurrent name queries use terms lookup");
            for (key, item) in &items {
                if query.matches(item) { answers.push((*key, item.clone())); }
            }
        }
        assert_eq!(answers.len(), 2, "the serving frame answers both distinct item queries");
        for (key, item) in answers {
            b.set_lookup_part(owner, key, None, item, Area::Empty, || unreachable!("a packed part id"));
        }
        b.end_node(owner, node(Role::Group, "Owner"), Area::Empty);
        let sibling = b.begin_node(3, Some(list.id()));
        b.end_node(sibling, node(Role::Group, "Other"), Area::Empty);
        end_root(&mut b, r);
        let other = root(&mut b, WindowId(1, 1), 10, other_list.id());
        end_root(&mut b, other);
        apply(&mut tree, finish(&mut b, Area::Empty, |_| Some(7)));
        for (_, item) in &items {
            assert!(tree.nodes.values().any(|n| n.name == item.name), "both sources' answers appear in one tree: {}", item.name);
        }
        acknowledge(&mut b, 6);
        assert_eq!(b.take_host_lookups_done(), vec![40], "the serving frame acknowledges its host request");
        assert!(b.take_host_lookups_done().is_empty(), "a host lookup is acknowledged only once");

        apply(&mut tree, draw(&mut b, None, false, false, 8));
        acknowledge(&mut b, 0);
        assert!(b.take_host_lookups_done().is_empty(), "an ordinary frame acknowledges no host lookup");
        for (_, item) in &items {
            assert!(tree.nodes.values().any(|n| n.name == item.name), "the union sticky set survives an ordinary frame: {}", item.name);
        }

        assert!(b.request_lookup(LookupSource::Native(7), "name=Item"), "the next lookup requests a replacement sticky set");
        apply(&mut tree, draw(&mut b, Some(None), true, false, 8));
        acknowledge(&mut b, 7);
        assert!(tree.node(part).is_some(), "the next lookup installs its replacement answer");
        for (_, item) in &items {
            assert!(!tree.nodes.values().any(|n| n.name == item.name), "the next lookup replaces both sources' prior answers: {}", item.name);
        }
        assert!(b.take_host_lookups_done().is_empty(), "a later native lookup does not repeat the host acknowledgement");

        assert!(b.request_lookup(LookupSource::Host(41), ""), "an empty host query requests a snapshot frame");
        assert!(b.lookups.is_empty(), "an empty host query creates no materialisation query");
        assert!(b.take_host_lookups_done().is_empty(), "a host snapshot is not acknowledged before its frame");
        apply(&mut tree, draw(&mut b, None, false, false, 9));
        acknowledge(&mut b, 0);
        assert_eq!(b.take_host_lookups_done(), vec![41], "the next frame acknowledges the empty host query");
        assert!(b.take_host_lookups_done().is_empty(), "a host snapshot is acknowledged only once");
        assert!(tree.node(part).is_some(), "a host snapshot preserves the current sticky answer");

        b.set_consumers(0);
        assert!(!b.request_lookup(LookupSource::Native(6), "name=Item"), "disabled consumers cannot schedule a lookup");
        assert!(finish(&mut b, Area::Empty, |_| Some(6)).is_empty(), "disabled consumers emit no updates");
        acknowledge(&mut b, 0);
    }

    /// A node drawn with nothing of it on screen (clipped away, a row scrolled past a list's
    /// edge) is offscreen, with no bounds; scrolled back, it is on screen where it stands. So is
    /// a part drawn as an area of its own (a list's row that is no widget), where its area
    /// shows when the frame finishes; a part drawn as none keeps the bounds it carries.
    #[test]
    fn a_node_clipped_out_of_view_is_offscreen_until_it_shows() {
        let mut pool = CxDrawListPool::default();
        let list = pool.alloc();
        let area = |rect_id| Area::Rect(RectArea { draw_list_id: list.id(), rect_id, redraw_id: 1 });
        let (row, part_row) = (area(0), area(1));
        let carried = makepad_a11y::Rect { x: 0.0, y: 90.0, w: 100.0, h: 20.0 };
        let mut b = active();
        let mut tree = makepad_a11y::mirror::Tree::default();
        let frame = |b: &mut CxA11y, tree: &mut makepad_a11y::mirror::Tree, shown: Option<makepad_a11y::Rect>| {
            b.begin_frame();
            let r = root(b, WindowId(0, 1), 1, list.id());
            let t = b.begin_node(2, Some(list.id()));
            b.end_node(t, node(Role::ListItem, "Row"), row);
            let owner = b.begin_node(3, Some(list.id()));
            b.set_part(owner, 7, None, node(Role::ListItem, "Part row"), part_row, || unreachable!("a part id"));
            b.set_part(owner, 8, None, Node { bounds: carried, ..node(Role::ListItem, "Own bounds") }, Area::Empty, || unreachable!("a part id"));
            b.end_node(owner, node(Role::List, "List"), Area::Empty);
            end_root(b, r);
            b.finish_frame(Area::Empty, |_| Some(1), |a| if a == row || a == part_row { shown } else { None }, |_| None, |_, bytes| {
                tree.apply(makepad_a11y::wire::decode_update(&bytes).unwrap());
            });
            let get = |id| tree.node(id).cloned().expect("drawn");
            (get(NodeId::widget(2)), get(NodeId::part(3, 1)), get(NodeId::part(3, 2)))
        };
        let (row, part, own) = frame(&mut b, &mut tree, None);
        assert!(row.states.contains(States::OFFSCREEN) && row.bounds.is_empty(), "clipped away: offscreen, no bounds");
        assert!(part.states.contains(States::OFFSCREEN) && part.bounds.is_empty(), "a part's row clipped away too");
        assert!(!own.states.contains(States::OFFSCREEN) && own.bounds == carried, "a part with no area of its own keeps its bounds");
        let on = makepad_a11y::Rect { x: 0.0, y: 40.0, w: 100.0, h: 20.0 };
        let (row, part, own) = frame(&mut b, &mut tree, Some(on));
        assert!(!row.states.contains(States::OFFSCREEN), "scrolled back into view: on screen");
        assert_eq!(row.bounds, on);
        assert!(!part.states.contains(States::OFFSCREEN) && part.bounds == on, "the part's row where its area shows");
        assert_eq!(own.bounds, carried);
    }

    #[test]
    fn text_follows_an_alignment_that_moves_its_node_after_its_semantics() {
        let mut pool = CxDrawListPool::default();
        let list = pool.alloc();
        let mut b = active();
        b.begin_frame();
        let r = root(&mut b, WindowId(0, 1), 1, list.id());
        let t = b.begin_node(2, Some(list.id()));
        // the field drew at y 66 and measured its line there; the row it sits in then centred it
        // 9 lower and the list moved it 2 right
        let mut field = node(Role::TextField, "Search");
        field.text = Some(TextInfo {
            content: "ab".into(),
            lines: vec![makepad_a11y::LineBox { start: 0, rect: makepad_a11y::Rect { x: 104.0, y: 68.5, w: 12.0, h: 13.0 }, baseline: 78.5 }],
            glyph_x: vec![104.0, 110.0, 116.0],
            ..Default::default()
        });
        b.set_text_origin(t, [104.0, 66.0]);
        b.end_node(t, field, Area::Empty);
        end_root(&mut b, r);
        let mut messages = Vec::new();
        b.finish_frame(Area::Empty, |_| Some(1), |_| None, |_| Some([106.0, 75.0]), |w, bytes| messages.push((w, bytes)));
        let update = makepad_a11y::wire::decode_update(&messages[0].1).unwrap();
        let text = update.nodes.iter().find(|n| n.id == NodeId::widget(2)).and_then(|n| n.text.clone()).expect("the field's text");
        let line = text.lines[0];
        assert_eq!((line.rect.x, line.rect.y, line.baseline, text.glyph_x), (106.0, 77.5, 87.5, vec![106.0, 112.0, 118.0]), "the line box and glyphs are where the field was put, not where it drew");
    }

    #[test]
    fn annotating_cached_panels_preserves_links_without_reviving_replaced_content() {
        let mut pool = CxDrawListPool::default();
        let main = pool.alloc();
        let content = pool.alloc();
        let mut builder = active();
        let mut tree = Tree::new();
        for frame in 1..=3 {
            builder.begin_frame();
            let root = root(&mut builder, WindowId(0, 1), 1, main.id());
            if frame != 2 {
                let uid = if frame == 1 { 2 } else { 4 };
                let panel = builder.begin_node(uid, Some(content.id()));
                let button = builder.begin_node(uid + 1, Some(content.id()));
                builder.end_node(button, node(Role::Button, "Panel control"), Area::Empty);
                builder.end_node(panel, node(Role::Group, "Content"), Area::Empty);
            }
            // Dock annotates bodies whose areas still exist, including the cached
            // selected body and the previous body after its list was replaced.
            for uid in [2, 4] {
                builder.set_part(root, uid, None, Node {
                    id: NodeId::widget(uid),
                    role: Role::TabPanel,
                    name: "Panel".into(),
                    ..Default::default()
                }, Area::Empty, || unreachable!("existing widget"));
            }
            end_root(&mut builder, root);
            for update in finish(&mut builder, Area::Empty, |list| {
                Some(if list == main.id() { frame } else if frame == 3 { 3 } else { 1 })
            }) {
                tree.apply(update);
            }
            let panel = NodeId::widget(if frame == 3 { 4 } else { 2 });
            assert_eq!(tree.node(NodeId::widget(1)).unwrap().children, [panel]);
            assert_eq!(tree.node(panel).unwrap().role, Role::TabPanel);
            assert_eq!(tree.node(panel).unwrap().children, [NodeId::widget(panel.uid() + 1)]);
            assert_eq!(tree.nodes.len(), 3);
        }
    }

    /// An icon button wrapped in a tip has no name of its own: the tip's text names it, and a
    /// control with a name keeps it. A frame that redraws nothing keeps the tip's name; a new
    /// tip text renames the control.
    #[test]
    fn a_nameless_control_in_a_tip_is_named_by_the_tip() {
        let mut pool = CxDrawListPool::default();
        let main = pool.alloc();
        let content = pool.alloc();
        let mut builder = active();
        let mut tree = Tree::new();
        let frame = |builder: &mut CxA11y, tree: &mut Tree, frame: u64, tip: Option<&str>, content_redraw: u64| {
            builder.begin_frame();
            let root = root(builder, WindowId(0, 1), 1, main.id());
            if let Some(text) = tip {
                for (tip, control, name) in [(2, 3, ""), (4, 5, "Open")] {
                    let t = builder.begin_node(tip, Some(content.id()));
                    let c = builder.begin_node(control, Some(content.id()));
                    builder.end_node(c, node(Role::Button, name), Area::Empty);
                    builder.end_node(t, Node { role: Role::Tooltip, description: text.into(), ..Default::default() }, Area::Empty);
                }
            }
            end_root(builder, root);
            for update in finish(builder, Area::Empty, |list| Some(if list == main.id() { frame } else { content_redraw })) {
                tree.apply(update);
            }
            let name = |uid| tree.node(NodeId::widget(uid)).expect("drawn").name.clone();
            (name(3), name(5))
        };
        let named = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(frame(&mut builder, &mut tree, 1, Some("Fit the whole map"), 1), named("Fit the whole map", "Open"));
        assert_eq!(frame(&mut builder, &mut tree, 2, None, 1), named("Fit the whole map", "Open"), "cached: the tip's name stays");
        assert_eq!(frame(&mut builder, &mut tree, 3, Some("Home"), 2), named("Home", "Open"), "a new tip text renames it");
    }

    #[test]
    fn hiding_a_cached_popup_prunes_its_cached_children() {
        let mut pool = CxDrawListPool::default();
        let main = pool.alloc();
        let popup = pool.alloc();
        let mut builder = active();
        builder.begin_frame();
        let root = root(&mut builder, WindowId(0, 1), 1, main.id());
        let menu = builder.begin_node(2, Some(popup.id()));
        let item = builder.begin_node(3, Some(popup.id()));
        builder.end_node(item, node(Role::MenuItem, "Open"), Area::Empty);
        builder.end_node(menu, node(Role::Menu, "Menu"), Area::Empty);
        end_root(&mut builder, root);
        let mut tree = Tree::new();
        tree.apply(finish(&mut builder, Area::Empty, |_| Some(1)).pop().unwrap());
        assert_eq!(tree.nodes.len(), 3);

        builder.begin_frame();
        let root = self::root(&mut builder, WindowId(0, 1), 1, main.id());
        builder.set_part(root, 0, None, Node {
            id: NodeId::widget(2),
            role: Role::Menu,
            states: States::HIDDEN,
            ..Default::default()
        }, Area::Empty, || unreachable!("an existing widget needs no part id"));
        end_root(&mut builder, root);
        tree.apply(finish(&mut builder, Area::Empty, |list| {
            Some(if list == main.id() { 2 } else { 1 })
        }).pop().unwrap());
        assert_eq!(tree.nodes.len(), 1);
        assert!(tree.node(NodeId::widget(1)).unwrap().children.is_empty());
    }

    #[test]
    fn pruning_focus_and_reactivation() {
        let mut pool = CxDrawListPool::default();
        let list = pool.alloc();
        let area = Area::Rect(RectArea {
            draw_list_id: list.id(),
            rect_id: 0,
            redraw_id: 1,
        });
        let mut b = active();
        b.begin_frame();
        let r = root(&mut b, WindowId(0, 1), 1, list.id());
        let g = b.begin_node(2, Some(list.id()));
        let c = b.begin_node(3, Some(list.id()));
        b.end_node(c, node(Role::Button, "Save"), Area::Empty);
        b.end_node(g, Node::default(), area);
        end_root(&mut b, r);
        let u = finish(&mut b, area, |_| Some(1)).pop().unwrap();
        assert!(u.full);
        assert_eq!(
            u.focus,
            NodeId(1),
            "pruned focus owner maps to nearest emitted ancestor"
        );
        assert_eq!(u.nodes.len(), 2);
        assert_eq!(
            u.nodes.iter().find(|n| n.id == NodeId(1)).unwrap().children,
            [NodeId(3)]
        );
        assert!(u
            .notifications
            .contains(&Notification::FocusChanged(NodeId(1))));
        assert!(!b.set_consumers(6));
        b.begin_frame();
        assert!(
            finish(&mut b, area, |_| Some(1)).is_empty(),
            "cached unchanged tree sends nothing"
        );
        assert!(!b.set_consumers(0));
        assert!(!b.on, "no consumers stops building");
        assert_eq!(b.windows[&key(WindowId(0, 1))].records.len(), 3, "off keeps the window's records, including pruned owners");
        assert!(b.set_consumers(2));
        b.begin_frame();
        let r = root(&mut b, WindowId(0, 1), 1, list.id());
        end_root(&mut b, r);
        assert!(finish(&mut b, Area::Empty, |_| Some(2))[0].full);
    }

    #[test]
    fn yielded_content_keeps_its_parent_after_the_window_returns_a_step() {
        let mut pool = CxDrawListPool::default();
        let list = pool.alloc();
        let mut b = active();
        b.begin_frame();
        let outer = b.begin_node(9, None);
        let r = root(&mut b, WindowId(0, 1), 1, list.id());
        let p = b.begin_node(2, Some(list.id()));
        b.suspend_node(p);
        b.end_node(p, node(Role::List, "Rows"), Area::Empty);
        end_root(&mut b, r);
        b.end_node(outer, Node::default(), Area::Empty);
        // The caller fills the yielded list outside the Window's Rust stack frame.
        let row = b.begin_node(3, Some(list.id()));
        let child = b.begin_node(4, Some(list.id()));
        b.end_node(child, node(Role::Button, "Row action"), Area::Empty);
        b.end_node(row, node(Role::ListItem, "Row"), Area::Empty);
        let outer = b.begin_node(9, None);
        assert_eq!(b.window_root(outer), 0);
        let r = root(&mut b, WindowId(0, 1), 1, list.id());
        let p = b.begin_node(2, Some(list.id()));
        b.end_node(p, node(Role::List, "Rows"), Area::Empty);
        end_root(&mut b, r);
        b.end_node(outer, Node::default(), Area::Empty);
        let mut tree = Tree::new();
        tree.apply(finish(&mut b, Area::Empty, |_| Some(1)).pop().unwrap());
        assert_eq!(tree.node(NodeId(1)).unwrap().children, [NodeId(2)]);
        assert_eq!(tree.node(NodeId(2)).unwrap().children, [NodeId(3)]);
        assert_eq!(tree.node(NodeId(3)).unwrap().children, [NodeId(4)]);
        assert!(b.suspended.is_empty());
    }

    #[test]
    fn focus_prefers_emitted_owner_over_pruned_alias() {
        let mut pool = CxDrawListPool::default();
        let list = pool.alloc();
        let area = Area::Rect(RectArea {
            draw_list_id: list.id(),
            rect_id: 0,
            redraw_id: 1,
        });
        let mut b = active();
        b.begin_frame();
        let r = root(&mut b, WindowId(0, 1), 1, list.id());
        let wrapper = b.begin_node(2, Some(list.id()));
        let input = b.begin_node(3, Some(list.id()));
        b.end_node(input, node(Role::TextField, "Edit"), area);
        b.end_node(wrapper, Node::default(), area);
        end_root(&mut b, r);
        assert_eq!(finish(&mut b, area, |_| Some(1))[0].focus, NodeId(3));
    }

    #[test]
    fn cached_segments_append_in_order_then_redrawn_and_freed_segments_disappear() {
        let mut pool = CxDrawListPool::default();
        let main = pool.alloc();
        let cached = pool.alloc();
        let mut b = active();
        b.begin_frame();
        let r = root(&mut b, WindowId(0, 1), 1, main.id());
        for uid in [2, 3] {
            let t = b.begin_node(uid, Some(cached.id()));
            b.end_node(t, node(Role::Button, "Cached"), Area::Empty);
        }
        end_root(&mut b, r);
        let mut mirror = Tree::new();
        mirror.apply(finish(&mut b, Area::Empty, |_| Some(1)).pop().unwrap());
        b.begin_frame();
        let r = root(&mut b, WindowId(0, 1), 1, main.id());
        let t = b.begin_node(4, Some(main.id()));
        b.end_node(t, node(Role::StaticText, "New"), Area::Empty);
        end_root(&mut b, r);
        let u = finish(&mut b, Area::Empty, |id| {
            Some(if id == main.id() { 2 } else { 1 })
        })
        .pop()
        .unwrap();
        assert!(u.removed.is_empty());
        mirror.apply(u);
        assert_eq!(
            mirror.node(NodeId(1)).unwrap().children,
            [NodeId(4), NodeId(2), NodeId(3)]
        );
        // Only the cached list is redrawn; its omitted node 3 goes away.
        b.begin_frame();
        let r = root(&mut b, WindowId(0, 1), 1, main.id());
        let t = b.begin_node(2, Some(cached.id()));
        b.end_node(t, node(Role::Button, "Changed"), Area::Empty);
        end_root(&mut b, r);
        let u = finish(&mut b, Area::Empty, |_| Some(2)).pop().unwrap();
        assert_eq!(u.removed, [NodeId(3)]);
        mirror.apply(u);
        assert_eq!(
            mirror.node(NodeId(1)).unwrap().children,
            [NodeId(2), NodeId(4)]
        );
        b.begin_frame();
        let u = finish(&mut b, Area::Empty, |id| (id == main.id()).then_some(2))
            .pop()
            .unwrap();
        assert_eq!(u.removed, [NodeId(2)]);
        mirror.apply(u);
        assert_eq!(mirror.node(NodeId(1)).unwrap().children, [NodeId(4)]);
    }

    #[test]
    fn resumed_draws_merge_children_without_duplicates_and_windows_are_isolated() {
        let mut pool = CxDrawListPool::default();
        let list = pool.alloc();
        let mut b = active();
        b.begin_frame();
        for child in [2, 3, 2] {
            let r = root(&mut b, WindowId(0, 1), 1, list.id());
            let t = b.begin_node(child, Some(list.id()));
            b.end_node(t, node(Role::Button, "Step"), Area::Empty);
            end_root(&mut b, r);
        }
        let r = root(&mut b, WindowId(1, 1), 4, list.id());
        end_root(&mut b, r);
        let updates = finish(&mut b, Area::Empty, |_| Some(1));
        assert_eq!(updates.len(), 2);
        let first = updates.iter().find(|u| u.root == NodeId(1)).unwrap();
        assert_eq!(
            first
                .nodes
                .iter()
                .find(|n| n.id == NodeId(1))
                .unwrap()
                .children,
            [NodeId(2), NodeId(3)]
        );
        assert_eq!(
            updates
                .iter()
                .find(|u| u.root == NodeId(4))
                .unwrap()
                .nodes
                .len(),
            1
        );
        b.close_window(WindowId(0, 1));
        assert_eq!(b.windows.len(), 1);
    }

    #[test]
    fn precise_diff_notifications_utf8_caret_live_and_focus() {
        let mut pool = CxDrawListPool::default();
        let list = pool.alloc();
        let area = Area::Rect(RectArea {
            draw_list_id: list.id(),
            rect_id: 0,
            redraw_id: 1,
        });
        let mut b = active();
        for (i, content) in ["aéz", "aê😀z"].iter().enumerate() {
            b.begin_frame();
            let r = root(&mut b, WindowId(0, 1), 1, list.id());
            let t = b.begin_node(2, Some(list.id()));
            let mut n = node(Role::TextField, if i == 0 { "Old" } else { "New" });
            n.live = Live::Polite;
            n.value = content.to_string();
            n.states = States::FOCUSABLE;
            n.text = Some(TextInfo {
                content: content.to_string(),
                selection: (content.len() as u32, content.len() as u32),
                ..Default::default()
            });
            b.end_node(t, n, area);
            end_root(&mut b, r);
            if i == 1 {
                b.announce("Saved", Live::Assertive);
            }
            // the field on screen where it drew
            let drawn = makepad_a11y::Rect { x: 0.0, y: 0.0, w: 10.0, h: 10.0 };
            let u = finish_shown(&mut b, if i == 0 { Area::Empty } else { area }, |_| {
                Some(i as u64 + 1)
            }, |a| (a == area).then_some(drawn))
            .pop()
            .unwrap();
            if i == 1 {
                assert!(!u.full);
                assert_eq!(u.nodes.len(), 1);
                assert_eq!(u.focus, NodeId(2));
                for expected in [
                    Notification::NameChanged(NodeId(2)),
                    Notification::ValueChanged(NodeId(2)),
                    Notification::CaretMoved(NodeId(2)),
                    Notification::LiveRegionChanged(NodeId(2)),
                    Notification::FocusChanged(NodeId(2)),
                    Notification::TextChanged {
                        node: NodeId(2),
                        start: 1,
                        removed: 2,
                        inserted: 6,
                    },
                    Notification::Announce {
                        text: "Saved".into(),
                        live: Live::Assertive,
                    },
                ] {
                    assert!(
                        u.notifications.contains(&expected),
                        "missing {expected:?}: {:?}",
                        u.notifications
                    );
                }
                assert!(u.notifications.iter().any(|n| matches!(
                    n,
                    Notification::StatesChanged {
                        node: NodeId(2),
                        ..
                    }
                )));
            }
        }
        b.begin_frame();
        let mut updates = Vec::new();
        b.finish_frame(
            area,
            |_| Some(2),
            |_| {
                Some(makepad_a11y::Rect {
                    x: 42.0,
                    y: 0.0,
                    w: 10.0,
                    h: 10.0,
                })
            },
            |_| None,
            |_, bytes| updates.push(makepad_a11y::wire::decode_update(&bytes).unwrap()),
        );
        assert_eq!(
            updates[0].nodes[0].bounds.x, 42.0,
            "retained areas follow transforms without a redraw"
        );
        assert!(updates[0].notifications.is_empty());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_snapshot_request_draws_only_when_the_app_changed_since_its_tree_was_built() {
        use crate::{draw_list::DrawList, event::Event, window::WindowHandle};
        use makepad_a11y::consumer::REMOTE;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let window = WindowHandle::new(&mut cx);
        let wid = window.window_id();
        let list = DrawList::new(&mut cx);
        cx.draw_lists[list.id()].redraw_id = 1;
        // one snapshot request as the HAL sends it: the builder on, an empty lookup, the frame it
        // asks for (if any), then the builder off; whether it owed a frame, and that frame only
        // to the request (its CPU the request's), whether it published a tree, what it acknowledged
        let request = |cx: &mut Cx, seq: u32, unnamed: bool| {
            cx.platform_ops.clear();
            cx.a11y_consumers_changed(REMOTE);
            cx.a11y_lookup(seq, "");
            let drew = cx.need_redrawing();
            let answer = cx.a11y_take_answer_frame();
            if drew {
                cx.new_draw_event = Default::default();
                cx.a11y.begin_frame();
                let r = root(&mut cx.a11y, wid, 1, list.id());
                let t = cx.a11y.begin_node(2, Some(list.id()));
                if unnamed { cx.a11y.path_unknown(t); }
                cx.a11y.end_node(t, node(Role::Button, "Save"), Area::Empty);
                end_root(&mut cx.a11y, r);
                cx.a11y_finish_frame();
            }
            let acked: Vec<u32> = cx.platform_ops.iter().filter_map(|op| match op { CxOsOp::A11yLookupDone { seq } => Some(*seq), _ => None }).collect();
            let updated = cx.platform_ops.iter().any(|op| matches!(op, CxOsOp::A11yUpdate { .. }));
            cx.a11y_consumers_changed(0);
            (drew, answer, updated, acked)
        };
        assert_eq!(request(&mut cx, 5, false), (true, true, true, vec![5]), "the first request builds the tree in a frame only it asked for, which acknowledges it");
        assert!(!cx.a11y.on, "between requests the builder is off");
        assert_eq!(request(&mut cx, 6, false), (false, false, false, vec![6]), "with nothing changed since, a request is acknowledged at once, with no frame and no update");
        assert_eq!(request(&mut cx, 7, false), (false, false, false, vec![7]), "and so is the next one");
        cx.call_event_handler(&Event::Signal);
        let (drew, answer, ..) = request(&mut cx, 8, false);
        assert_eq!((drew, answer), (true, true), "an event that reached the app (it may change the tree without a redraw) makes the next request build, in a frame only it asked for");
        // a node whose path the widget layer cannot name (one never in its graph): the frame after
        // the one that found it asks again, and once that one could not name it either, the tree
        // of an app that did not change is answered at once
        set_path_resolver(|_, _, _| None);
        cx.call_event_handler(&Event::Signal);
        assert!(request(&mut cx, 11, true).0, "a request after a change builds, and finds the unnamed path");
        assert!(request(&mut cx, 12, true).0, "the next one builds again: a later frame may name it");
        assert!(!request(&mut cx, 13, true).0, "it stayed unnamed: with nothing changed since, the tree is answered at once");
        cx.call_event_handler(&Event::Signal);
        cx.a11y_consumers_changed(REMOTE);
        cx.a11y_lookup(9, "");
        cx.redraw_all();
        assert!(!cx.a11y_take_answer_frame(), "a frame the app asks for before the request's draws is the app's too");
        cx.a11y_consumers_changed(0);
        cx.a11y_consumers_changed(REMOTE);
        cx.a11y_lookup(10, "");
        assert!(!cx.platform_ops.iter().any(|op| matches!(op, CxOsOp::A11yLookupDone { seq: 10 })), "a redraw waiting is a change: the frame acknowledges the request, not the request itself");
        assert!(!cx.a11y_take_answer_frame(), "a frame the app owed already is the app's, not the request's");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_virtual_clock_snapshot_refreshes_on_the_next_draw_after_release() {
        use crate::event::Event;
        use makepad_a11y::consumer::REMOTE;
        let mut title = "Welcome";
        let mut cx = Cx::new(Box::new(move |cx, event| match event {
            Event::Signal => title = "Ready",
            Event::Draw(_) if cx.a11y.on => {
                let root = cx.a11y.begin_node(1, None);
                cx.a11y.begin_window(WindowId(0, 1));
                cx.a11y.end_window();
                cx.a11y.end_node(root, node(Role::Window, title), Area::Empty);
            }
            _ => {}
        }));
        let request = |cx: &mut Cx, seq| {
            cx.a11y_consumers_changed(REMOTE);
            cx.a11y_lookup_with_clock(seq, "", true);
            let acked = cx.platform_ops.iter().any(|op|
                matches!(op, CxOsOp::A11yLookupDone { seq: done } if *done == seq)
            );
            assert!(acked, "a virtual-clock snapshot with a built tree must be acknowledged before another step");
            cx.a11y_consumers_changed(0);
        };
        cx.a11y_consumers_changed(REMOTE);
        cx.call_draw_event(0.0);
        cx.a11y_consumers_changed(0);
        cx.redraw_all();
        request(&mut cx, 1);

        cx.platform_ops.clear();
        cx.call_event_handler(&Event::Signal);
        cx.call_draw_event(1.0);
        let published = cx.platform_ops.iter().any(|op| match op {
            CxOsOp::A11yUpdate { bytes, .. } => makepad_a11y::wire::decode_update(bytes).unwrap()
                .nodes.iter().any(|n| n.name == "Ready"),
            _ => false,
        });
        assert!(published, "the stepped frame must publish the changed window title after the request released its hold");
        assert!(!cx.a11y.on, "one stepped draw must finish the outstanding tree build");
        request(&mut cx, 2);
        assert!(!cx.need_redrawing(), "reading the current tree must not ask for a frame: a read never makes the app unsettled");
        assert!(cx.a11y.on, "the builder stays on after the read for the next stepped draw");
    }

    /// A frame that draws some lists keeps the other lists' nodes as they were built, so it makes
    /// the tree current only when no event reached the app since: an event can change what a
    /// widget describes without a redraw (a 3D view took a hover's pointer and only the status
    /// bar drew). Before, every frame marked the tree current, and each snapshot after it was
    /// answered with the view's description from before the move, for as long as the app idled.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_frame_that_draws_some_lists_after_an_event_leaves_the_tree_to_build_again() {
        use crate::{draw_list::DrawList, event::Event};
        use makepad_a11y::consumer::REMOTE;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let list = DrawList::new(&mut cx);
        cx.a11y_consumers_changed(REMOTE);
        cx.call_draw_event(0.0);
        assert!(cx.a11y_tree_current(), "the frame that draws every window builds the tree");
        cx.redraw_list(list.id());
        cx.call_draw_event(0.0);
        assert!(cx.a11y_tree_current(), "a frame that draws some lists with no event since keeps it current");
        cx.call_event_handler(&Event::Signal);
        cx.redraw_list(list.id());
        cx.call_draw_event(0.0);
        assert!(!cx.a11y_tree_current(), "after an event, a frame that draws some lists keeps the others' nodes as they were: not current");
        cx.platform_ops.clear();
        cx.a11y_lookup(3, "");
        let acked = cx.platform_ops.iter().any(|op| matches!(op, CxOsOp::A11yLookupDone { seq: 3 }));
        assert!(cx.need_redrawing() && !acked, "so a snapshot draws every window, not answered from that tree");
        cx.call_draw_event(0.0);
        let acked = cx.platform_ops.iter().any(|op| matches!(op, CxOsOp::A11yLookupDone { seq: 3 }));
        assert!(acked && cx.a11y_tree_current(), "the frame that draws every window answers it and builds the tree");
    }

    #[test]
    fn a11y_action_uses_the_area_its_widget_refreshed() {
        use crate::{draw_list::{CxRectArea, DrawList}, event::Event, window::WindowHandle};
        use std::{cell::Cell, rc::Rc};

        let widget_area = Rc::new(Cell::new(None));
        let handler_area = widget_area.clone();
        let mut cx = Cx::new(Box::new(move |cx, event| {
            if let Event::A11yAction(req) = event {
                if let Some(area) = handler_area.get() {
                    cx.a11y.refresh_node_area(req.node, area);
                }
            }
        }));
        let window = WindowHandle::new(&mut cx);
        let wid = window.window_id();
        let list = DrawList::new(&mut cx);
        cx.draw_lists[list.id()].redraw_id = 1;
        cx.draw_lists[list.id()].rect_areas.push(CxRectArea {
            rect: Rect { pos: dvec2(0.0, 0.0), size: dvec2(80.0, 24.0) },
            draw_clip: (dvec2(0.0, 0.0), dvec2(80.0, 24.0)),
        });
        let area = RectArea { draw_list_id: list.id(), rect_id: 0, redraw_id: 1 };
        cx.a11y.set_consumers(makepad_a11y::consumer::REMOTE);
        cx.a11y.begin_frame();
        let r = root(&mut cx.a11y, wid, 1, list.id());
        let field = cx.a11y.begin_node(2, Some(list.id()));
        cx.a11y.end_node(field, node(Role::TextField, "Name"), Area::Rect(area));
        end_root(&mut cx.a11y, r);
        cx.a11y_finish_frame();
        cx.a11y.set_consumers(0);
        cx.draw_lists[list.id()].redraw_id = 2;
        let fresh_area = Area::Rect(RectArea { redraw_id: 2, ..area });

        let focus = |cx: &mut Cx, req| {
            cx.dispatch_a11y_action(wid, ActionRequest {
                req, node: NodeId::widget(2), action: Actions::FOCUS, arg: makepad_a11y::ActionArg::None,
            });
            let Some(CxOsOp::A11yActionDone { req: done, result, refused: None }) = cx.platform_ops.pop_back() else {
                panic!("missing focus completion");
            };
            assert_eq!(done, req);
            result
        };
        assert_eq!(focus(&mut cx, 1), ActionResult::Unsupported as u8);
        assert_ne!(cx.keyboard.key_focus(), fresh_area);

        widget_area.set(Some(fresh_area));
        cx.new_draw_event = Default::default();
        assert_eq!(focus(&mut cx, 2), ActionResult::Fallback as u8);
        assert_eq!(cx.keyboard.key_focus(), fresh_area);
        assert!(cx.need_redrawing(), "the focus fallback requests a redraw");
    }

    #[test]
    fn actions_claim_focus_tap_reject_disabled_and_report_unknown_nodes() {
        use crate::{
            draw_list::{CxRectArea, DrawList},
            event::Event,
            window::WindowHandle,
        };
        use makepad_a11y::ActionArg;
        use std::{cell::RefCell, rc::Rc};
        let events = Rc::new(RefCell::new(Vec::new()));
        let observed = events.clone();
        let mut cx = Cx::new(Box::new(move |cx, event| match event {
            Event::A11yAction(req) => {
                observed.borrow_mut().push("action");
                if req.action == Actions::SET_VALUE {
                    cx.a11y.record_action(req.req, ActionResult::Handled);
                }
            }
            Event::MouseDown(_) => observed.borrow_mut().push("down"),
            Event::MouseUp(_) => observed.borrow_mut().push("up"),
            // the node's widget answers its key focus the way a text field does
            Event::KeyFocus(kf) => cx.set_key_focus_takes_text(kf.focus, true),
            _ => {}
        }));
        let window = WindowHandle::new(&mut cx);
        let wid = window.window_id();
        let list = DrawList::new(&mut cx);
        cx.draw_lists[list.id()].redraw_id = 1;
        cx.draw_lists[list.id()].rect_areas.push(CxRectArea {
            rect: Rect {
                pos: dvec2(10.0, 20.0),
                size: dvec2(80.0, 24.0),
            },
            draw_clip: (dvec2(0.0, 0.0), dvec2(100.0, 100.0)),
        });
        let area = Area::Rect(RectArea {
            draw_list_id: list.id(),
            rect_id: 0,
            redraw_id: 1,
        });
        cx.a11y.set_consumers(4);
        cx.a11y.begin_frame();
        let r = root(&mut cx.a11y, wid, 1, list.id());
        let t = cx.a11y.begin_node(2, Some(list.id()));
        let mut n = node(Role::Button, "Save");
        n.bounds = makepad_a11y::Rect {
            x: 10.0,
            y: 20.0,
            w: 80.0,
            h: 24.0,
        };
        cx.a11y.end_node(t, n, area);
        end_root(&mut cx.a11y, r);
        cx.a11y_finish_frame();
        for (action, node, expected) in [
            (Actions::FOCUS, NodeId(2), ActionResult::Fallback),
            (Actions::PRESS, NodeId(2), ActionResult::Fallback),
            (Actions::SET_VALUE, NodeId(2), ActionResult::Handled),
            (Actions::INCREMENT, NodeId(2), ActionResult::Unsupported),
            (Actions::PRESS, NodeId(99), ActionResult::NoSuchNode),
        ] {
            cx.dispatch_a11y_action(
                wid,
                ActionRequest {
                    req: 17,
                    node,
                    action,
                    arg: ActionArg::None,
                },
            );
            let Some(CxOsOp::A11yActionDone { req, result, refused: None }) = cx.platform_ops.pop_back() else {
                panic!("missing completion")
            };
            assert_eq!(req, 17);
            assert_eq!(result, expected as u8, "action {action:?}");
            if action == Actions::FOCUS {
                assert!(cx.key_focus_takes_text(), "a FOCUS action hands the focus over as a press does: its holder says it takes text");
            }
        }
        assert_eq!(cx.keyboard.key_focus(), area);
        assert_eq!(
            events.borrow().as_slice(),
            ["action", "action", "down", "up", "action", "action"]
        );
        cx.a11y
            .windows
            .get_mut(&key(wid))
            .unwrap()
            .records
            .get_mut(&NodeId(2))
            .unwrap()
            .node
            .states
            .insert(States::DISABLED);
        events.borrow_mut().clear();
        cx.dispatch_a11y_action(
            wid,
            ActionRequest {
                req: 18,
                node: NodeId(2),
                action: Actions::PRESS,
                arg: ActionArg::None,
            },
        );
        assert!(events.borrow().is_empty());
        assert_eq!(
            cx.platform_ops.pop_back(),
            Some(CxOsOp::A11yActionDone {
                req: 18,
                result: ActionResult::Disabled as u8,
                refused: None,
            })
        );
    }

    #[test]
    fn a_part_press_never_falls_back_to_a_click() {
        use crate::{draw_list::{CxRectArea, DrawList}, event::Event, window::WindowHandle};
        use std::{cell::RefCell, rc::Rc};

        const RETIRING_KEY: u64 = 2;
        let owner = NodeId::widget(2);
        let child = NodeId::widget(3);
        let events = Rc::new(RefCell::new(Vec::new()));
        let observed = events.clone();
        let mut cx = Cx::new(Box::new(move |cx, event| match event {
            Event::A11yAction(req) => {
                observed.borrow_mut().push("action");
                if cx.a11y.action_part_key(req.node) == Some(RETIRING_KEY) {
                    cx.a11y.retire_parts(owner.uid());
                }
            }
            Event::MouseDown(_) => observed.borrow_mut().push("down"),
            Event::MouseUp(_) => observed.borrow_mut().push("up"),
            _ => {}
        }));
        let window = WindowHandle::new(&mut cx);
        let wid = window.window_id();
        let list = DrawList::new(&mut cx);
        cx.draw_lists[list.id()].redraw_id = 1;
        cx.draw_lists[list.id()].rect_areas.push(CxRectArea {
            rect: Rect { pos: dvec2(0.0, 0.0), size: dvec2(80.0, 24.0) },
            draw_clip: (dvec2(0.0, 0.0), dvec2(80.0, 24.0)),
        });
        let area = Area::Rect(RectArea { draw_list_id: list.id(), rect_id: 0, redraw_id: 1 });
        cx.a11y.set_consumers(makepad_a11y::consumer::REMOTE);
        assert!(cx.a11y.request_lookup(LookupSource::Native(1), "name=Overflow"), "the overflow lookup requests a frame");
        cx.a11y.begin_frame();
        let r = root(&mut cx.a11y, wid, 1, list.id());
        let t = cx.a11y.begin_node(owner.uid(), Some(list.id()));
        let c = cx.a11y.begin_node(child.uid(), Some(list.id()));
        cx.a11y.end_node(c, node(Role::Button, "Child"), area);
        cx.a11y.set_part(t, child.uid(), None, Node { id: child, ..node(Role::Tab, "Tab") }, area, || unreachable!("existing child"));
        for (key, name) in [(1, "Part"), (0, "Zero"), (RETIRING_KEY, "Retiring")] {
            cx.a11y.set_part(t, key, None, node(Role::Button, name), area, || unreachable!("packed part"));
        }
        cx.a11y.part_floor = u32::from(u16::MAX);
        cx.a11y.set_lookup_part(t, 4, None, node(Role::Button, "Overflow"), area, || 5);
        cx.a11y.end_node(t, node(Role::Group, "Owner"), area);
        end_root(&mut cx.a11y, r);
        cx.a11y_finish_frame();

        let records = &cx.a11y.windows[&key(wid)].records;
        assert_eq!(records[&child].node.role, Role::Tab, "the parent annotated the real child");
        let parts = &records[&owner].parts;
        let (part, zero, retiring, overflow) = (parts[&1], parts[&0], parts[&RETIRING_KEY], parts[&4]);
        assert_eq!(overflow, NodeId::widget(5), "the overflow part has a widget-format ID");

        let no_click = &["action"][..];
        let click = &["action", "down", "up"][..];
        for (case, target, action, result, expected_events) in [
            ("part press", part, Actions::PRESS, ActionResult::Unsupported, no_click),
            ("part select", part, Actions::SELECT, ActionResult::Unsupported, no_click),
            ("part toggle", part, Actions::TOGGLE, ActionResult::Unsupported, no_click),
            ("zero-key part", zero, Actions::PRESS, ActionResult::Unsupported, no_click),
            ("overflow part", overflow, Actions::PRESS, ActionResult::Unsupported, no_click),
            ("part focus", part, Actions::FOCUS, ActionResult::Fallback, no_click),
            ("plain widget", owner, Actions::PRESS, ActionResult::Fallback, click),
            ("annotated widget", child, Actions::PRESS, ActionResult::Fallback, click),
            ("retired during delivery", retiring, Actions::PRESS, ActionResult::Unsupported, no_click),
        ] {
            assert!(cx.a11y.node_area(wid, target).is_some_and(|(_, bounds, _)| !bounds.is_empty()), "{case} needs clickable bounds");
            events.borrow_mut().clear();
            cx.dispatch_a11y_action(wid, ActionRequest { req: 1, node: target, action, arg: makepad_a11y::ActionArg::None });
            assert_eq!(cx.platform_ops.pop_back(), Some(CxOsOp::A11yActionDone { req: 1, result: result as u8, refused: None }), "{case} completion");
            assert_eq!(events.borrow().as_slice(), expected_events, "{case} delivered events");
            if action == Actions::FOCUS {
                assert_eq!(cx.keyboard.key_focus(), area, "part focus reaches the owner's area");
            }
        }
        assert!(cx.a11y.node_area(wid, retiring).is_none(), "the owner retired the part during delivery");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn native_press_and_queued_ui_act_report_their_origins() {
        use crate::event::Event;
        use makepad_hal::{self as hal, CmdWriter, EventStore, HalEvent, Id, OpenReq};
        use makepad_remote::{Out, Req};
        use std::{cell::RefCell, rc::Rc};

        let origins = Rc::new(RefCell::new(Vec::new()));
        let observed = origins.clone();
        let mut cx = Cx::new(Box::new(move |cx, event| match event {
            Event::A11yAction(request) => {
                assert_eq!(request.action, Actions::PRESS);
                observed.borrow_mut().push(cx.injected_by());
                cx.a11y.record_action(request.req, ActionResult::Handled);
            }
            Event::TextInput(_) => observed.borrow_mut().push(cx.injected_by()),
            _ => {}
        }));
        let session = hal::hal_open(&OpenReq { backend: hal::backend_id::HEADLESS, ..Default::default() }).session;
        assert_ne!(session, 0);
        let window = Id::new(0, 1);
        let mut writer = CmdWriter::new(session);
        writer.window_create(window, hal::window_kind::NORMAL, Id::NONE, [0., 0., 80., 24.], false);
        cx.a11y.set_consumers(makepad_a11y::consumer::TEST);
        cx.a11y.begin_frame();
        let root = cx.a11y.begin_node(1, None);
        cx.a11y.begin_window(WindowId(0, 1));
        let button = cx.a11y.begin_node(2, None);
        cx.a11y.end_node(button, Node { actions: Actions::PRESS, ..node(Role::Button, "Save") }, Area::Empty);
        end_root(&mut cx.a11y, root);
        cx.a11y.finish_frame(Area::Empty, |_| None, |_| None, |_| None, |_, bytes| writer.a11y_update(window, &bytes));
        hal::hal_submit(&writer.buf());

        // Queue the command without waiting for its completion on this same thread.
        let command = Req::parse(&format!("ui act press node=2 w={session}:0 timeout_ms=0"));
        let mut reply = Vec::new();
        hal::a11y::dispatch_local(&command, &mut Out::new(&mut reply));
        let mut store = EventStore::new(session, 64, 4096);
        let mut buf = store.buf();
        let count = hal::hal_pump(0, &mut buf);
        for (time, event) in store.reader(count, buf.arena_len) {
            if matches!(event, HalEvent::A11yAction { .. }) {
                cx.hal_intake(time, event);
            }
        }
        writer.clear();
        writer.quit();
        hal::hal_submit(&writer.buf());
        assert_eq!(origins.borrow().len(), 1, "ui act must reach the handler: {}", String::from_utf8_lossy(&reply));
        assert!(origins.borrow()[0].is_some(), "queued ui act must be injected");
        assert_eq!(cx.injected_by(), None);

        let mut bytes = Vec::new();
        makepad_a11y::wire::encode_action(&ActionRequest {
            req: 1, node: NodeId::widget(2), action: Actions::PRESS, arg: Default::default(),
        }, &mut bytes);
        cx.hal_intake(0, HalEvent::A11yAction { window, bytes: &bytes, flags: 0 });
        assert_eq!(origins.borrow()[1], None, "a native accessibility press must reach the handler as local input");
        {
            let _command = crate::remote::remote_input_scope_by(&cx, "driver");
            cx.hal_intake(0, HalEvent::A11yAction { window, bytes: &bytes, flags: hal::input::MOD_INJECTED });
            cx.a11y_type_fallback("text".into());
        }
        assert_eq!(&origins.borrow()[2..], &[Some("driver".into()), Some("driver".into())],
            "synchronous presses and fallback typing inherit their command's sender");
        assert_eq!(cx.injected_by(), None);
    }

    #[test]
    fn off_does_no_builder_work() {
        let mut b = CxA11y::default();
        for _ in 0..100_000 {
            if std::hint::black_box(b.on) {
                b.begin_frame();
            }
            b.finish_frame(
                Area::Empty,
                |_| panic!("list lookup while off"),
                |_| panic!("bounds lookup while off"),
                |_| panic!("origin lookup while off"),
                |_, _| panic!("update while off"),
            );
        }
        assert_eq!(b.frame, 0);
        assert_eq!(b.windows.capacity(), 0);
        assert_eq!(b.stack.capacity(), 0);
        assert_eq!(b.window_stack.capacity(), 0);
        assert_eq!(b.announcements.capacity(), 0);
    }
