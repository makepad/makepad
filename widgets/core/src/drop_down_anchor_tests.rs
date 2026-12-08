    use super::*;
    use crate::makepad_script::script;
    use crate::makepad_platform::event::{ScrollEvent, ScrollPhase};
    use std::cell::Cell;

    fn popup(cx: &mut Cx) -> PopupMenu {
        cx.with_vm(|vm| {
            let value = vm.eval(script! {
                use mod.prelude.widgets.*
                PopupMenu{}
            });
            PopupMenu::script_from_value(vm, value)
        })
    }

    #[test]
    fn popup_anchor_rect_applies_camera_scale_and_translation() {
        let rect = Rect {
            pos: dvec2(110.0, 70.0),
            size: dvec2(80.0, 24.0),
        };
        let half = PopupAnchorTransform {
            scale: 0.5,
            translation: dvec2(20.0, -5.0),
        }
        .rect(rect);
        assert_eq!(half.pos, dvec2(75.0, 30.0));
        assert_eq!(half.size, dvec2(40.0, 12.0));

        let double = PopupAnchorTransform {
            scale: 2.0,
            translation: dvec2(-30.0, 15.0),
        }
        .rect(rect);
        assert_eq!(double.pos, dvec2(190.0, 155.0));
        assert_eq!(double.size, dvec2(160.0, 48.0));

        for transform in [
            PopupAnchorTransform {
                scale: 0.5,
                translation: dvec2(20.0, -5.0),
            },
            PopupAnchorTransform {
                scale: 2.0,
                translation: dvec2(-30.0, 15.0),
            },
        ] {
            let event = Event::Scroll(ScrollEvent {
                window_id: WindowId(1, 1),
                scroll: dvec2(8.0, -4.0),
                abs: dvec2(110.0, 70.0),
                modifiers: KeyModifiers::default(),
                handled_x: Cell::new(false),
                handled_y: Cell::new(false),
                is_mouse: true,
                time: 0.0,
                phase: ScrollPhase::None,
            });
            assert!(matches!(
                transform_popup_event(&event, transform),
                Some(Event::Scroll(event))
                    if event.abs == transform.point(dvec2(110.0, 70.0))
                        && event.scroll == dvec2(8.0, -4.0) * transform.scale
            ));
        }
    }

    #[test]
    fn popup_cache_can_retire_one_isolate_heap() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(crate::script_mod);
        let global = cx.global::<PopupMenuGlobal>().clone();
        let first = popup(&mut cx);
        let second = popup(&mut cx);
        {
            let mut map = global.map.borrow_mut();
            map.insert(
                PopupMenuKey {
                    heap: 11,
                    template: ScriptValue::NIL,
                },
                first,
            );
            map.insert(
                PopupMenuKey {
                    heap: 22,
                    template: ScriptValue::NIL,
                },
                second,
            );
        }
        assert_eq!(DropDown::retire_popup_menus_for_heap(&mut cx, 11), 1);
        let map = global.map.borrow();
        assert!(!map.keys().any(|key| key.heap == 11));
        assert!(map.keys().any(|key| key.heap == 22));
    }
