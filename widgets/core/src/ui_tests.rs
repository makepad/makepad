use super::*;
use crate::{
    button::ButtonWidgetRefExt,
    check_box::CheckBoxWidgetRefExt,
    desktop_style::{install, DesktopStyle, StyleSheet},
    makepad_draw::cx_draw::CxDraw,
    portal_list::{PortalList, PortalListWidgetRefExt},
    radio_button::RadioButtonWidgetRefExt,
    test_alloc::measured,
    text_input::TextInputWidgetRefExt,
};

const SIZE: DVec2 = dvec2(400., 400.);

/// A panel on its own pass, drawn so that its controls have areas a redraw can name.
struct Panel {
    root: WidgetRef,
    pass: DrawPass,
    list: DrawList2d,
}

impl Panel {
    fn new(cx: &mut Cx, view: impl FnOnce(&mut ScriptVm) -> ScriptValue) -> Self {
        let root = cx.with_vm(|vm| {
            let value = view(vm);
            WidgetRef::script_from_value(vm, value)
        });
        let mut panel = Self { root, pass: DrawPass::new(cx), list: DrawList2d::new(cx) };
        panel.draw(cx);
        panel
    }

    fn draw(&mut self, cx: &mut Cx) {
        self.draw_with(cx, |_, _, _| ());
    }

    fn draw_with(&mut self, cx: &mut Cx, mut rows: impl FnMut(&mut PortalList, &mut Cx2d, &mut Scope)) {
        self.pass.set_size(cx, SIZE);
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(cx, &event);
        let cx = &mut Cx2d::new(&mut draw);
        cx.begin_pass(&self.pass, None);
        self.list.begin_always(cx);
        cx.begin_root_turtle(SIZE, Layout::flow_down());
        let scope = &mut Scope::empty();
        while let Some(step) = self.root.draw_walk(cx, scope, Walk::fill()).step() {
            if let Some(mut list) = step.borrow_mut::<PortalList>() {
                rows(&mut list, cx, scope);
            }
        }
        cx.end_pass_sized_turtle();
        self.list.end(cx);
        cx.end_pass(&self.pass);
    }

    /// Whether `show` changed what is on screen: by a redraw, or by a repaint of drawn values it
    /// patched in place, as an animator's cut does.
    fn redraws(&self, cx: &mut Cx, show: impl FnOnce(&mut Ui<'_>)) -> bool {
        let pass = self.pass.draw_pass_id();
        cx.new_draw_event = Default::default();
        cx.passes[pass].paint_dirty = false;
        show(&mut self.root.ui(cx));
        cx.new_draw_event.will_redraw() || cx.passes[pass].paint_dirty
    }

    /// How often `show` allocated, with every lookup it makes already made once.
    fn allocations(&self, cx: &mut Cx, show: impl Fn(&mut Ui<'_>)) -> usize {
        show(&mut self.root.ui(cx));
        measured(|| show(&mut self.root.ui(cx)))
    }
}

fn on_cx(test: impl FnOnce(&mut Cx) + Send + 'static) {
    crate::on_test_cx(|| test(&mut crate::checkout_test_cx()));
}

/// One of each control these handlers read.
fn controls(cx: &mut Cx) -> Panel {
    Panel::new(cx, |vm| crate::script_eval!(vm, {
        use mod.prelude.widgets.*
        use mod.widgets.*
        View{
            width: Fill height: Fill flow: Down
            title := Label{text: "title"}
            go := Button{text: "Go"}
            pick := RadioButton{text: "Pick"}
            check := CheckBox{text: "Check"}
            level := Slider{text: "Level" min: 0. max: 1.}
            menu := DropDown{labels: ["A" "B"]}
            field := TextInput{text: "field"}
            group := View{height: Fit go := Button{text: "Other"} stop := Button{text: "Stop"}}
        }
    }))
}

/// What each of these widgets reports when it is used.
fn act(cx: &mut Cx, acts: &[(&WidgetRef, Act)]) -> ActionsBuf {
    cx.capture_actions(|cx| {
        for (widget, act) in acts {
            let uid = widget.widget_uid();
            assert_ne!(uid, WidgetUid(0), "the acting widget exists");
            match act {
                Act::Click => cx.widget_action(uid, ButtonAction::Clicked(KeyModifiers::default())),
                Act::Radio => cx.widget_action(uid, RadioButtonAction::Clicked),
                Act::Check(on) => cx.widget_action(uid, CheckBoxAction::Change(*on)),
                Act::Slide(action) => cx.widget_action(uid, action.clone()),
                Act::Select(item) => cx.widget_action(uid, DropDownAction::Select(*item)),
                Act::Text(action) => cx.widget_action(uid, action.clone()),
            }
        }
    })
}

enum Act {
    Click,
    Radio,
    Check(bool),
    Slide(SliderAction),
    Select(usize),
    Text(TextInputAction),
}

fn found<T>(all: ActionVec<T>) -> Vec<T> {
    all.into_iter().collect()
}

#[test]
fn widget_path_accepts_live_id_and_slice() {
    on_cx(|cx| {
        let panel = controls(cx);
        let ui = &mut panel.root.ui(cx);
        let go = ui.at(id!(go)).widget_uid();
        assert_ne!(go, WidgetUid(0));
        assert_eq!(ui.at(ids!(go)).widget_uid(), go);
        let nested: &[LiveId] = ids!(group.go);
        let other = ui.at(nested).widget_uid();
        assert_ne!(other, go);
        assert_eq!(ui.at(ids!(group.go)).widget_uid(), other);
        assert_eq!(ui.within(id!(group)).at(id!(go)).widget_uid(), other);
    });
}

/// From inside a widget's own methods, where the reference to it is borrowed.
#[test]
fn a_widgets_own_view_shows_and_reads_its_controls() {
    on_cx(|cx| {
        let panel = controls(cx);
        let actions = act(cx, &[(&panel.root.child(id!(go)), Act::Click), (&panel.root.child(id!(check)), Act::Check(true))]);
        let view = panel.root.borrow_mut::<crate::View>().unwrap();
        assert_eq!(found(view.clicks(cx, &actions)), [id!(go)]);
        assert_eq!(found(view.checks(cx, &actions)), [(id!(check), true)]);
        view.ui(cx).text(id!(title), "own").within(id!(group)).text(id!(go), "nested");
        assert_eq!(measured(|| _ = view.ui(cx).text(id!(title), "own")), 0);
        drop(view);
        let texts = [ids!(title).as_slice(), ids!(go), ids!(group.go)].map(|path| panel.root.widget(cx, path).text());
        assert_eq!(texts, ["own", "Go", "nested"]);
    });
}

#[test]
fn a_click_on_a_repeated_name_is_no_lookup_clash() {
    crate::on_test_cx(|| {
        // Its own context: a pooled one would go on checking in later tests.
        let cx = &mut Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        cx.with_vm(crate::script_mod);
        let panel = controls(cx);
        cx.widget_tree().check_lookup_clashes(None);
        let other = panel.root.widget(cx, ids!(group.go));
        let actions = act(cx, &[(&other, Act::Click)]);
        assert_eq!(found(panel.root.clicks(cx, &actions)), []);
        assert_eq!(found(panel.root.widget(cx, ids!(group)).clicks(cx, &actions)), [id!(go)]);
        assert_eq!(cx.widget_tree().lookup_clashes(), [""; 0]);
        panel.root.ui(cx).at(id!(go));
        assert_eq!(cx.widget_tree().lookup_clashes().len(), 1, "code that asks for the name is told");
    });
}

#[test]
fn action_vec_inline_zero_alloc_and_spills_past_one() {
    let mut total = 0;
    let inline = measured(|| {
        for value in ActionVec::<usize>::Empty {
            total += value;
        }
        let mut one = ActionVec::Empty;
        assert!(one.is_empty() && one.first().is_none());
        one.push(7usize);
        assert_eq!((one.len(), one.first()), (1, Some(&7)));
        for value in one {
            total += value;
        }
    });
    assert_eq!((inline, total), (0, 7));
    let mut many = ActionVec::Empty;
    let spilled = measured(|| (0..100).for_each(|value| many.push(value)));
    assert!(spilled > 0, "the counter sees a spill");
    assert_eq!((many.len(), many.first(), many.is_empty()), (100, Some(&0), false));
    assert_eq!(found(many), (0..100).collect::<Vec<_>>());
}

#[test]
fn unchanged_text_neither_allocates_nor_redraws() {
    on_cx(|cx| {
        let panel = controls(cx);
        for id in [id!(title), id!(go), id!(pick), id!(check), id!(field)] {
            let show = |ui: &mut Ui<'_>| {
                ui.text(id, format_args!("{} baud", 9600));
            };
            assert!(panel.redraws(cx, show), "{id}: a new text draws");
            assert_eq!(panel.root.widget(cx, &[id]).text(), "9600 baud");
            assert!(!panel.redraws(cx, show), "{id}: the same text does not");
            assert_eq!(panel.allocations(cx, show), 0, "{id}: the same text allocates nothing");
        }

        let ui = &mut panel.root.ui(cx);
        ui.text_or_hide(id!(title), None::<&str>);
        assert!(!ui.at(id!(title)).visible());
        ui.text_or_hide(id!(title), Some("back"));
        assert!(ui.at(id!(title)).visible());
        assert_eq!(ui.at(id!(title)).text(), "back");
    });
}

#[test]
fn unchanged_labels_slice_neither_allocates_nor_redraws() {
    on_cx(|cx| {
        let panel = controls(cx);
        let show = |ui: &mut Ui<'_>| {
            ui.labels(id!(menu), &["A", "B", "C"]);
        };
        assert!(panel.redraws(cx, show), "a new list draws");
        assert!(!panel.redraws(cx, show), "the same list does not");
        assert_eq!(panel.allocations(cx, show), 0);
        let menu = panel.root.drop_down(cx, id!(menu).as_path());
        assert!(menu.has_labels(&["A".into(), "B".into(), "C".into()]));
        assert!(!panel.redraws(cx, |ui| menu.set_labels(ui.cx, vec!["A".into(), "B".into(), "C".into()])));
        assert!(panel.redraws(cx, |ui| _ = ui.labels(id!(menu), &["A", "B"])), "a shorter list is another list");

        assert!(panel.redraws(cx, |ui| _ = ui.selected(id!(menu), 1).value(id!(level), 0.5)));
        assert!(!panel.redraws(cx, |ui| _ = ui.selected(id!(menu), 1).value(id!(level), 0.5)));
        assert_eq!((menu.selected_item(), panel.root.slider(cx, ids!(level)).value()), (1, Some(0.5)));
    });
}

#[test]
fn active_redraws_only_on_change() {
    on_cx(|cx| {
        let mut panel = controls(cx);
        for id in [id!(go), id!(pick), id!(check)] {
            assert!(!panel.redraws(cx, |ui| _ = ui.active(id, false)), "{id} starts off");
            assert!(panel.redraws(cx, |ui| _ = ui.active(id, true)), "{id} turns on");
            panel.draw(cx);
            assert!(!panel.redraws(cx, |ui| _ = ui.active(id, true)), "{id} is on");
            assert!(panel.redraws(cx, |ui| _ = ui.active(id, false)), "{id} turns off");
        }

        const TABLE: [(LiveId, u8); 3] = [(id!(go), 1), (id!(pick), 2), (id!(check), 3)];
        let shown = |cx: &mut Cx| {
            (
                panel.root.button(cx, ids!(go)).active(),
                panel.root.radio_button(cx, ids!(pick)).active(cx),
                panel.root.check_box(cx, ids!(check)).active(cx),
            )
        };
        panel.root.ui(cx).choose(&TABLE, Some(2));
        assert_eq!(shown(cx), (false, true, false));
        panel.root.ui(cx).choose(&TABLE, choice_of(&TABLE, id!(check)));
        assert_eq!(shown(cx), (false, false, true));
        panel.root.ui(cx).choose(&TABLE, None);
        assert_eq!(shown(cx), (false, false, false));
        assert_eq!(choice_of(&TABLE, id!(menu)), None);

        // Every control answers a repeated `enable` the same way.
        for id in [id!(go), id!(pick), id!(check), id!(level), id!(menu), id!(field)] {
            for on in [false, true] {
                panel.root.ui(cx).enable(id, on);
                assert_eq!(panel.root.widget(cx, &[id]).disabled(cx), !on, "{id}");
                assert!(!panel.redraws(cx, |ui| _ = ui.enable(id, on)), "{id} enable {on} again");
            }
        }
    });
}

#[test]
fn active_survives_a_style_reload() {
    let mut cx = Cx::new(Box::new(|_, _| {}));
    cx.with_vm(|vm| {
        crate::script_mod(vm);
        let source = crate::script_eval!(vm, {use mod.widgets.* Button{text: "On"}});
        let mut button = Button::script_from_value(vm, source);
        let lanes = |vm: &mut ScriptVm, button: &mut Button| {
            vm.with_cx_mut(|cx| {
                let (mut face, mut label) = ([-1.0], [-1.0]);
                button.draw_bg.get_instance(cx, id!(active), &mut face);
                button.draw_text.get_instance(cx, id!(active), &mut label);
                (face[0], label[0])
            })
        };
        vm.with_cx_mut(|cx| button.set_active(cx, true));
        assert_eq!(lanes(vm, &mut button), (1.0, 1.0));
        for (style, dark) in [(DesktopStyle::Windows2000, false), (DesktopStyle::Macos, true)] {
            install(vm, StyleSheet::load(style.sheet(dark)));
            vm.with_reload(crate::script_mod);
            button.script_apply(vm, &Apply::ScriptReapply, &mut Scope::empty(), source);
            assert!(button.active(), "{}", style.id());
            assert_eq!(lanes(vm, &mut button), (1.0, 1.0), "{}: the new face shows it", style.id());
        }
        vm.with_cx_mut(|cx| button.set_active(cx, false));
        assert_eq!(lanes(vm, &mut button), (0.0, 0.0));

        // A host that writes the face's own value keeps it through an apply.
        vm.with_cx_mut(|cx| button.draw_bg.set_dyn_instance(cx, id!(active), &[1.0]));
        let text = crate::script_eval!(vm, {{text: "Off"}});
        button.script_apply(vm, &Apply::Eval, &mut Scope::empty(), text);
        assert_eq!(lanes(vm, &mut button).0, 1.0);

        let source = crate::script_eval!(vm, {use mod.widgets.* ButtonFlat{active: true}});
        let mut button = Button::script_from_value(vm, source);
        assert!(button.active());
        assert_eq!(lanes(vm, &mut button), (1.0, 1.0), "a design can start one on");
    });
}

#[test]
fn check_box_text_redraws() {
    on_cx(|cx| {
        let panel = controls(cx);
        let check = panel.root.check_box(cx, ids!(check));
        let radio = panel.root.radio_button(cx, ids!(pick));
        assert!(panel.redraws(cx, |ui| check.set_text(ui.cx, "new")));
        assert!(panel.redraws(cx, |ui| radio.set_text(ui.cx, "new")));
        assert_eq!((check.text().as_str(), radio.text().as_str()), ("new", "new"));
        assert!(!panel.redraws(cx, |ui| {
            check.set_text(ui.cx, "new");
            radio.set_text(ui.cx, "new");
        }));
    });
}

#[test]
fn clicks_checks_sliders_dropdowns_follow_the_ids_lookup_rule() {
    on_cx(|cx| {
        let panel = controls(cx);
        let root = panel.root.clone();
        // Straight from the design: no lookup has named these to the widget tree yet.
        let child = |id| root.child(id);
        let nested = |id| root.child(id!(group)).child(id);
        let changed = |text: &str| Act::Text(TextInputAction::Changed(text.into()));
        let actions = act(cx, &[
            (&child(id!(go)), Act::Click),
            (&child(id!(pick)), Act::Radio),
            (&nested(id!(stop)), Act::Click),
            (&nested(id!(go)), Act::Click),
            (&child(id!(check)), Act::Check(true)),
            (&child(id!(level)), Act::Slide(SliderAction::Slide(0.25))),
            (&child(id!(level)), Act::Slide(SliderAction::EndSlide(0.75))),
            (&child(id!(menu)), Act::Select(1)),
            (&child(id!(field)), Act::Text(TextInputAction::KeyFocus)),
            (&child(id!(field)), changed("typed")),
            (&child(id!(field)), changed("later")),
            (&child(id!(field)), Act::Text(TextInputAction::Returned("sent".into(), KeyModifiers::default()))),
        ]);
        assert_eq!(found(root.clicks(cx, &actions)), [id!(go), id!(pick), id!(stop)], "`go` is the first `go`");
        assert_eq!(found(root.child(id!(group)).clicks(cx, &actions)), [id!(stop), id!(go)]);
        assert_eq!(found(root.checks(cx, &actions)), [(id!(check), true)]);
        assert_eq!(found(root.sliders(cx, &actions)), [(id!(level), 0.25)]);
        assert_eq!(found(root.dropdowns(cx, &actions)), [(id!(menu), 1)]);
        assert_eq!(found(root.text_changes(cx, &actions)), [(id!(field), "typed")]);
        assert_eq!(found(root.text_returns(cx, &actions)), [(id!(field), "sent")]);
        // The same answers a lookup per control gives.
        assert!(root.button(cx, ids!(go)).clicked(&actions) && root.radio_button(cx, ids!(pick)).clicked(&actions));
        assert_eq!(root.check_box(cx, ids!(check)).changed(&actions), Some(true));
        assert_eq!(root.slider(cx, ids!(level)).slided(&actions), Some(0.25));
        assert_eq!(root.drop_down(cx, ids!(menu)).changed(&actions), Some(1));
        assert_eq!(root.text_input(cx, ids!(field)).changed(&actions).as_deref(), Some("typed"));

        // Only a control's first action counts, as `slided` has it.
        let level = child(id!(level));
        let grabbed = act(cx, &[
            (&level, Act::Slide(SliderAction::StartSlide)),
            (&level, Act::Slide(SliderAction::Slide(0.5))),
        ]);
        assert_eq!(root.slider(cx, ids!(level)).slided(&grabbed), None);
        assert!(root.sliders(cx, &grabbed).is_empty());
        let typed = act(cx, &[(&level, Act::Slide(SliderAction::TextSlide(0.5)))]);
        assert_eq!(found(root.sliders(cx, &typed)), [(id!(level), 0.5)]);
        let reset = act(cx, &[(&level, Act::Slide(SliderAction::Reset(0.1)))]);
        assert_eq!(found(root.sliders(cx, &reset)), [(id!(level), 0.1)]);

        let one = act(cx, &[(&child(id!(go)), Act::Click)]);
        for actions in [&ActionsBuf::new(), &one] {
            let count = measured(|| {
                assert_eq!(root.clicks(cx, actions).len(), actions.len());
                assert!(root.checks(cx, actions).is_empty() && root.sliders(cx, actions).is_empty());
                assert!(root.dropdowns(cx, actions).is_empty() && root.text_changes(cx, actions).is_empty());
            });
            assert_eq!(count, 0, "{} actions", actions.len());
        }
    });
}

const GUEST: &str = r#"
    go := Button{text: "go"}
    pick := RadioButton{text: "pick"}
    check := CheckBox{text: "check"}
    level := Slider{text: "level"}
    menu := DropDown{labels: ["A" "B"]}
    field := TextInput{}
    guest_only := Button{text: "guest"}
"#;

/// Everything a guest's controls can report.
fn guest_acts(cx: &mut Cx, body: &WidgetRef) -> ActionsBuf {
    act(cx, &[
        (&body.child(id!(go)), Act::Click),
        (&body.child(id!(guest_only)), Act::Click),
        (&body.child(id!(pick)), Act::Radio),
        (&body.child(id!(check)), Act::Check(true)),
        (&body.child(id!(level)), Act::Slide(SliderAction::Slide(0.5))),
        (&body.child(id!(menu)), Act::Select(1)),
        (&body.child(id!(field)), Act::Text(TextInputAction::Changed("typed".into()))),
        (&body.child(id!(field)), Act::Text(TextInputAction::Returned("sent".into(), KeyModifiers::default()))),
    ])
}

fn assert_names_nothing(cx: &Cx, root: &WidgetRef, actions: &Actions, what: &str) {
    assert_reads_nothing(cx, root, actions, what);
    if let Some(view) = root.borrow::<crate::View>() {
        assert_reads_nothing(cx, &*view, actions, what);
    }
}

fn assert_reads_nothing(cx: &Cx, root: &impl WidgetUi, actions: &Actions, what: &str) {
    assert_eq!(found(root.clicks(cx, actions)), [], "{what}");
    assert_eq!(found(root.checks(cx, actions)), [], "{what}");
    assert_eq!(found(root.sliders(cx, actions)), [], "{what}");
    assert_eq!(found(root.dropdowns(cx, actions)), [], "{what}");
    assert_eq!(found(root.text_changes(cx, actions)), [], "{what}");
    assert_eq!(found(root.text_returns(cx, actions)), [], "{what}");
}

/// A guest body names its controls after the host's, and one after none of them. Neither reaches
/// the host: not from the panel, not from the Splash itself, not from a list row around it.
#[test]
fn actions_in_an_isolate_name_nothing() {
    let mut cx = Cx::new(Box::new(|_, _| {}));
    let cx = &mut cx;
    cx.with_vm(crate::script_mod);
    for host_has_the_names in [true, false] {
        let panel = Panel::new(cx, |vm| if host_has_the_names {
            crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    flow: Down
                    guest := Splash{}
                    go := Button{}
                    pick := RadioButton{}
                    check := CheckBox{}
                    level := Slider{}
                    menu := DropDown{labels: ["A" "B"]}
                    field := TextInput{}
                }
            })
        } else {
            crate::script_eval!(vm, {use mod.prelude.widgets.* use mod.widgets.* View{flow: Down guest := Splash{}}})
        });
        let guest = panel.root.widget(cx, ids!(guest));
        guest.set_text(cx, GUEST);
        let actions = guest_acts(cx, &guest);
        assert_names_nothing(cx, &panel.root, &actions, "from the panel");
        assert_names_nothing(cx, &guest, &actions, "from the Splash");
        // The names do resolve inside the guest, so it is the boundary that stops them.
        assert!(!panel.root.widget(cx, ids!(guest.guest_only)).is_empty());
        assert_names_nothing(cx, &panel.root, &actions, "with the guest's names known");
    }

    let mut panel = Panel::new(cx, |vm| crate::script_eval!(vm, {
        use mod.prelude.widgets.*
        use mod.widgets.*
        View{
            width: Fill height: Fill
            list := PortalList{
                width: Fill height: Fill flow: Down
                Held := View{height: 100. go := Button{} guest := Splash{}}
                Bare := Splash{height: 100.}
            }
        }
    }));
    panel.draw_with(cx, |list, cx, scope| {
        list.draw_rows_with(cx, scope, 2, |row| if row == 0 { id!(Held) } else { id!(Bare) }, |_, _| ());
    });
    let list = panel.root.portal_list(cx, ids!(list));
    for row in 0..2 {
        let item = list.get_item(row).unwrap().1;
        let guest = if row == 0 { item.child(id!(guest)) } else { item.clone() };
        guest.set_text(cx, GUEST);
        let (group, item) = (list.widget_uid(), item.widget_uid());
        let actions = cx.capture_actions(|cx| {
            cx.group_widget_actions(group, item, |cx| {
                let actions = guest_acts(cx, &guest);
                cx.extend_actions(actions);
            })
        });
        assert!(list.any_items_with_actions(&actions), "row {row} carries the guest's actions");
        assert_eq!(found(list.row_clicks(cx, &actions)), [], "row {row}");
        assert_eq!(found(list.row_checks(cx, &actions)), [], "row {row}");
        assert_eq!(found(list.row_sliders(cx, &actions)), [], "row {row}");
        assert_eq!(found(list.row_dropdowns(cx, &actions)), [], "row {row}");
        assert_names_nothing(cx, &panel.root, &actions, "a row's guest, from the panel");
    }
}

#[test]
fn portal_list_draw_rows_and_row_actions() {
    on_cx(|cx| {
        let mut panel = Panel::new(cx, |vm| crate::script_eval!(vm, {
            use mod.prelude.widgets.*
            use mod.widgets.*
            View{
                width: Fill height: Fill
                list := PortalList{
                    width: Fill height: Fill flow: Down
                    Head := Label{height: 20.}
                    Press := Button{height: 30.}
                    Row := View{
                        height: 60. flow: Right
                        name := Label{}
                        open := Button{}
                        keep := CheckBox{}
                        gain := Slider{}
                        kind := DropDown{labels: ["A" "B"]}
                    }
                }
            }
        }));
        let list = panel.root.portal_list(cx, ids!(list));

        // Shorter than the list: the ask past the end draws no row.
        let mut shown = Vec::new();
        panel.draw_with(cx, |list, cx, scope| {
            list.draw_rows(cx, scope, 3, id!(Row), |ui, row| {
                shown.push(row);
                ui.text(id!(name), format_args!("row {row}")).show(id!(open), row != 1);
            });
        });
        assert_eq!(shown, [0, 1, 2]);
        assert!(list.get_item(3).is_none());
        let row = |list: &crate::PortalListRef, row| list.get_item(row).unwrap().1;
        assert_eq!(row(&list, 2).widget(cx, ids!(name)).text(), "row 2");
        assert!(!row(&list, 1).widget(cx, ids!(open)).visible());

        panel.draw_with(cx, |list, cx, scope| {
            let template = |row| match row {
                0 => id!(Head),
                1 => id!(Press),
                _ => id!(Row),
            };
            list.draw_rows_with(cx, scope, 100, template, |_, _| ());
        });
        assert!(list.get_item(99).is_none(), "only rows in view are made");
        assert_eq!([0, 1, 2].map(|at| list.get_item(at).unwrap().0), [id!(Head), id!(Press), id!(Row)]);

        let in_row = |cx: &mut Cx, at: usize, id: LiveId, what: Act| {
            let (group, item) = (list.widget_uid(), row(&list, at));
            let control = if id == id!(Press) { item.clone() } else { item.child(id) };
            cx.capture_actions(|cx| {
                cx.group_widget_actions(group, item.widget_uid(), |cx| {
                    let actions = act(cx, &[(&control, what)]);
                    cx.extend_actions(actions);
                })
            })
        };
        let click = in_row(cx, 3, id!(open), Act::Click);
        let check = in_row(cx, 2, id!(keep), Act::Check(true));
        let slide = in_row(cx, 4, id!(gain), Act::Slide(SliderAction::Slide(0.5)));
        let select = in_row(cx, 2, id!(kind), Act::Select(1));
        assert_eq!(found(list.row_clicks(cx, &click)), [(3, id!(open))]);
        assert_eq!(found(list.row_checks(cx, &check)), [(2, id!(keep), true)]);
        assert_eq!(found(list.row_sliders(cx, &slide)), [(4, id!(gain), 0.5)]);
        assert_eq!(found(list.row_dropdowns(cx, &select)), [(2, id!(kind), 1)]);
        let press = in_row(cx, 1, id!(Press), Act::Click);
        assert_eq!(found(list.row_clicks(cx, &press)), [(1, id!(Press))], "a row that is the button");
        assert!(panel.root.clicks(cx, &click).is_empty(), "a row's button is the list's to report");

        for (actions, count) in [(&ActionsBuf::new(), 0), (&click, 1), (&check, 0), (&slide, 0), (&select, 0)] {
            let allocated = measured(|| {
                assert_eq!(list.row_clicks(cx, actions).len(), count);
                _ = (list.row_checks(cx, actions), list.row_sliders(cx, actions), list.row_dropdowns(cx, actions));
            });
            assert_eq!(allocated, 0);
        }

        // A real press, through the list's own dispatch.
        let press = Event::A11yAction(a11y_tree::ActionRequest {
            req: 1,
            node: a11y_tree::NodeId::widget(row(&list, 3).child(id!(open)).widget_uid().0),
            action: a11y_tree::Actions::PRESS,
            arg: a11y_tree::ActionArg::None,
        });
        let actions = cx.capture_actions(|cx| panel.root.handle_event(cx, &press, &mut Scope::empty()));
        assert_eq!(found(list.row_clicks(cx, &actions)), [(3, id!(open))]);
    });
}
