use crate::{
    animator::{Animator, AnimatorImpl},
    button::ButtonAction,
    makepad_derive_widget::*,
    makepad_draw::*,
    widget::*,
};

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    let DesktopButtonType = set_type_default() do #(DesktopButtonType::script_api(vm))
    mod.widgets.DesktopButtonType = DesktopButtonType

    mod.widgets.DesktopButtonBase = #(DesktopButton::register_widget(vm))

    mod.widgets.DesktopButton = set_type_default() do mod.widgets.DesktopButtonBase{
        width: 46 height: 29
        draw_bg +: {
            button_type: instance(DesktopButtonType.Fullscreen)
            hover: instance(0.0)
            down: instance(0.0)
            window_focus: instance(1.0)
            color_unfocused: uniform(#b5b5b5)
            // Native floating and maximized states. The host owns both the
            // corner clip and the restore glyph on a composited window.
            native_window: instance(vec2(0.0))
            top_right_radius: uniform(0.0)

            color: uniform(theme.color_label_inner)
            color_hover: uniform(theme.color_label_inner_hover)
            color_down: uniform(theme.color_label_inner_down)

            bg_color: uniform(#00000000)
            bg_color_hover: uniform(#00000000)
            bg_color_down: uniform(#00000000)

            pixel: fn() {
                let sdf = Sdf2d.viewport(self.pos * self.rect_size)
                sdf.aa = sdf.aa * 3.0
                let sz = 4.5
                let c = self.rect_size * vec2(0.5, 0.5)

                // Draw background. Cross-fade premultiplied: the resting face is
                // transparent BLACK, so mixing straight-alpha drags rgb down toward black
                // on the way up, and `fill` multiplies by alpha a second time. That makes
                // the composite quadratic in `hover` and it dips ~47/255 darker than either
                // end halfway through the 100ms fade -- a dark flash trailing the pointer.
                let bg = Pal.premul(self.bg_color)
                    .mix(Pal.premul(self.bg_color_hover), self.hover)
                    .mix(Pal.premul(self.bg_color_down), self.down);
                let radius = self.top_right_radius * self.native_window.x
                if radius > 0.0 {
                    sdf.box_all(0., 0., self.rect_size.x, self.rect_size.y, 0., radius * 0.5, 0., 0.)
                } else {
                    sdf.rect(0., 0., self.rect_size.x, self.rect_size.y)
                }
                sdf.fill_premul(bg);

                let color = self.color
                    .mix(self.color_hover, self.hover)
                    .mix(self.color_down, self.down)

                let glyph = match self.button_type {
                    DesktopButtonType.WindowsMax => if self.native_window.y > 0.5 {
                        DesktopButtonType.WindowsMaxToggled
                    } else { DesktopButtonType.WindowsMax }
                    _ => self.button_type
                }
                match glyph {
                    DesktopButtonType.WindowsMin => {
                        sdf.move_to(c.x - sz, c.y)
                        sdf.line_to(c.x + sz, c.y)
                        sdf.stroke(color, 0.5 + 0.5 * self.draw_pass.dpi_dilate)
                        return sdf.result
                    }
                    DesktopButtonType.WindowsMax => {
                        sdf.rect(c.x - sz, c.y - sz, 2. * sz, 2. * sz)
                        sdf.stroke(color, 0.5 + 0.5 * self.draw_pass.dpi_dilate)
                        return sdf.result
                    }
                    DesktopButtonType.WindowsMaxToggled => {
                        // Only the top and right of the rear frame are exposed.
                        sdf.aa = self.draw_pass.dpi_factor
                        sdf.edge = 0.5
                        sdf.move_to(c.x - 2.5, c.y - 2.5)
                        sdf.line_to(c.x - 2.5, c.y - 4.5)
                        sdf.line_to(c.x + 4.5, c.y - 4.5)
                        sdf.line_to(c.x + 4.5, c.y + 2.5)
                        sdf.line_to(c.x + 2.5, c.y + 2.5)
                        sdf.stroke(color, 0.5)
                        sdf.rect(c.x - 4.5, c.y - 2.5, 7.0, 7.0)
                        sdf.stroke(color, 0.5)
                        return sdf.result
                    }
                    DesktopButtonType.WindowsClose => {
                        sdf.move_to(c.x - sz, c.y - sz)
                        sdf.line_to(c.x + sz, c.y + sz)
                        sdf.move_to(c.x - sz, c.y + sz)
                        sdf.line_to(c.x + sz, c.y - sz)
                        sdf.stroke(color, 0.5 + 0.5 * self.draw_pass.dpi_dilate)
                        return sdf.result
                    }
                    DesktopButtonType.XRMode => {
                        let w = 12.
                        let h = 8.
                        sdf.box(c.x - w, c.y - h, 2. * w, 2. * h, 2.)
                        sdf.circle(c.x - 5.5, c.y, 3.5)
                        sdf.subtract()
                        sdf.circle(c.x + 5.5, c.y, 3.5)
                        sdf.subtract()
                        sdf.circle(c.x, c.y + h - 0.75, 2.5)
                        sdf.subtract()
                        sdf.fill(color)
                        return sdf.result
                    }
                    DesktopButtonType.Fullscreen => {
                        let sz = 8.
                        sdf.rect(c.x - sz, c.y - sz, 2. * sz, 2. * sz)
                        sdf.rect(c.x - sz + 1.5, c.y - sz + 1.5, 2. * (sz - 1.5), 2. * (sz - 1.5))
                        sdf.subtract()
                        sdf.rect(c.x - sz + 4., c.y - sz - 2., 2. * (sz - 4.), 2. * (sz + 2.))
                        sdf.subtract()
                        sdf.rect(c.x - sz - 2., c.y - sz + 4., 2. * (sz + 2.), 2. * (sz - 4.))
                        sdf.subtract()
                        sdf.fill(color)
                        return sdf.result
                    }
                    DesktopButtonType.RecordOff => {
                        let rr = 5.0
                        sdf.circle(c.x, c.y, rr)
                        sdf.stroke(#ff3b30, 1.0 + 0.5 * self.draw_pass.dpi_dilate)
                        return sdf.result
                    }
                    DesktopButtonType.RecordOn => {
                        let rr = 5.0
                        sdf.circle(c.x, c.y, rr)
                        sdf.fill(#ff3b30)
                        return sdf.result
                    }
                    // macOS-style window controls an app draws in its own caption under a
                    // window manager in that style: the colour, the glyph on hover.
                    DesktopButtonType.MacClose => {
                        sdf.circle(c.x, c.y, 6.0)
                        sdf.fill(self.color_unfocused.mix(#ff5f57.mix(#e0443e, self.down), max(self.window_focus, self.hover)))
                        let g = 2.6
                        sdf.move_to(c.x - g, c.y - g)
                        sdf.line_to(c.x + g, c.y + g)
                        sdf.move_to(c.x - g, c.y + g)
                        sdf.line_to(c.x + g, c.y - g)
                        sdf.stroke(#4d0000.mix(#4d000000, 1.0 - self.hover), 1.1)
                        return sdf.result
                    }
                    DesktopButtonType.MacMin => {
                        sdf.circle(c.x, c.y, 6.0)
                        sdf.fill(self.color_unfocused.mix(#febc2e.mix(#d9a020, self.down), max(self.window_focus, self.hover)))
                        sdf.move_to(c.x - 3.2, c.y)
                        sdf.line_to(c.x + 3.2, c.y)
                        sdf.stroke(#985700.mix(#98570000, 1.0 - self.hover), 1.1)
                        return sdf.result
                    }
                    DesktopButtonType.MacMax => {
                        sdf.circle(c.x, c.y, 6.0)
                        sdf.fill(self.color_unfocused.mix(#28c840.mix(#1fa733, self.down), max(self.window_focus, self.hover)))
                        sdf.move_to(c.x - 3.0, c.y)
                        sdf.line_to(c.x + 3.0, c.y)
                        sdf.move_to(c.x, c.y - 3.0)
                        sdf.line_to(c.x, c.y + 3.0)
                        sdf.stroke(#006500.mix(#00650000, 1.0 - self.hover), 1.1)
                        return sdf.result
                    }
                }
                return #f00
            }
        }
        animator: Animator{
            hover: {
                default: @off
                off: AnimatorState{
                    from: {all: Forward {duration: 0.1}}
                    apply: {
                        draw_bg: {down: 0.0, hover: 0.0}
                    }
                }

                on: AnimatorState{
                    from: {
                        all: Forward {duration: 0.1}
                        down: Snap
                    }
                    apply: {
                        draw_bg: {
                            down: 0.0
                            hover: 1.0
                        }
                    }
                }

                down: AnimatorState{
                    from: {all: Snap}
                    apply: {
                        draw_bg: {
                            down: 1.0
                            hover: 1.0
                        }
                    }
                }
            }
        }
    }

}

#[derive(Clone, Copy, Debug, PartialEq, Script, ScriptHook)]
#[repr(u32)]
pub enum DesktopButtonType {
    WindowsMin = 1,
    WindowsMax = 2,
    WindowsMaxToggled = 3,
    WindowsClose = 4,
    XRMode = 5,
    #[pick]
    Fullscreen = 6,
    RecordOff = 7,
    RecordOn = 8,
    MacClose = 9,
    MacMin = 10,
    MacMax = 11,
}

#[derive(Script, ScriptHook, Widget, Animator)]
pub struct DesktopButton {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[apply_default]
    animator: Animator,
    #[walk]
    walk: Walk,
    #[visible]
    #[live(true)]
    visible: bool,
    #[redraw]
    #[live]
    draw_bg: DrawQuad,
}

impl Widget for DesktopButton {
    fn semantics(&self, cx: &Cx, node: &mut a11y_tree::Node) {
        let _ = cx;
        node.role = a11y_tree::Role::Button;
        makepad_platform::a11y::set_string(&mut node.name, &self.text());
        node.states = a11y_tree::States::FOCUSABLE;
        node.states
            .set(a11y_tree::States::DISABLED, self.disabled(cx));
        node.actions = a11y_tree::Actions::FOCUS | a11y_tree::Actions::PRESS;
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, _scope: &mut Scope) {
        if !self.visible && !matches!(event, Event::FingerCancel(_)) {
            return;
        }

        let uid = self.widget_uid();
        if self.animator_handle_event(cx, event).must_redraw() {
            self.draw_bg.redraw(cx);
        }

        match event.hits(cx, self.draw_bg.area()) {
            // only a primary click/touch counts, so e.g. a right-click or the mouse's
            // back button over the close button doesn't close the window
            Hit::FingerDown(fe) if fe.is_primary_hit() => {
                cx.widget_action(uid, ButtonAction::Pressed(fe.modifiers));
                self.animator_play(cx, ids!(hover.down));
            }
            Hit::FingerHoverIn(_) => {
                cx.set_cursor(MouseCursor::Hand);
                self.animator_play(cx, ids!(hover.on));
            }
            Hit::FingerHoverOut(_) => {
                self.animator_play(cx, ids!(hover.off));
            }
            Hit::FingerLongPress(_) => {
                cx.widget_action(uid, ButtonAction::LongPressed);
            }
            Hit::FingerUp(fe) if fe.is_primary_hit() => {
                if fe.is_over {
                    cx.widget_action(uid, ButtonAction::Clicked(fe.modifiers));
                    if fe.device.has_hovers() {
                        self.animator_play(cx, ids!(hover.on));
                    } else {
                        self.animator_play(cx, ids!(hover.off));
                    }
                } else {
                    cx.widget_action(uid, ButtonAction::Released(fe.modifiers));
                    self.animator_play(cx, ids!(hover.off));
                }
            }
            _ => (),
        };
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        if !self.visible {
            return DrawStep::done();
        }

        if !makepad_platform::hosted_by_window_manager() {
            if let Some(window) = cx.get_current_window_id() {
                let geom = &cx.windows[window].window_geom;
                let state = if geom.is_maximized || geom.is_fullscreen { [0.0, 1.0] } else { [1.0, 0.0] };
                self.draw_bg.draw_vars.set_dyn_instance(cx, id!(native_window), &state);
            }
        }
        let _ = self.draw_bg.draw_walk(cx, walk);
        DrawStep::done()
    }
}

impl DesktopButtonRef {
    pub fn set_window_focus(&self, cx: &Cx, focused: bool) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.draw_bg.draw_vars.set_dyn_instance(cx, id!(window_focus), &[if focused { 1.0 } else { 0.0 }]);
        }
    }

    pub fn clicked(&self, actions: &Actions) -> bool {
        if let Some(item) = actions.find_widget_action(self.widget_uid()) {
            matches!(item.cast(), ButtonAction::Clicked(_))
        } else {
            false
        }
    }
}

#[test]
fn windows_caption_buttons_match_the_title_and_compile_in_both_appearances() {
    use crate::desktop_style::{install, DesktopStyle, StyleSheet};

    let mut cx = Cx::new(Box::new(|_, _| {}));
    cx.with_vm(|vm| {
        crate::script_mod(vm);
        for dark in [false, true] {
            let sheet = DesktopStyle::Windows.sheet(dark);
            install(vm, StyleSheet::load(sheet));
            vm.with_reload(crate::script_mod);
            let bar = crate::script_eval!(vm, {mod.widgets.Window.caption_bar}).as_object().unwrap();
            let height = DesktopStyle::Windows.title_height();
            assert_eq!(vm.value(bar, id!(height)).as_f64(), Some(height));
            let buttons = vm.value(bar, id!(windows_buttons)).as_object().unwrap();
            for name in [id!(min), id!(max), id!(close)] {
                let template = vm.value(buttons, name);
                vm.capture_errors();
                let mut button = DesktopButton::script_from_value(vm, template);
                let shader = button.draw_bg.draw_vars.shader_id_in(vm);
                assert_eq!(button.walk.width, Size::Fixed(46.0));
                assert_eq!(button.walk.height, Size::Fixed(height));
                let errors = vm.take_errors();
                assert!(errors.is_empty() && shader.is_some(), "{} {name}: {errors:?}", sheet.id);
            }
        }
    });
}

#[test]
fn windows_2000_caption_buttons_are_16_by_14_with_close_set_apart() {
    use crate::desktop_style::{install, DesktopStyle, StyleSheet};

    let mut cx = Cx::new(Box::new(|_, _| {}));
    cx.with_vm(|vm| {
        install(vm, StyleSheet::load(DesktopStyle::Windows2000.sheet(false)));
        crate::script_mod(vm);
        let buttons = crate::script_eval!(vm, {mod.widgets.Window.caption_bar.windows_buttons}).as_object().unwrap();
        for (name, gap) in [(id!(min), 0.0), (id!(max), 0.0), (id!(close), 2.0)] {
            let template = vm.value(buttons, name);
            vm.capture_errors();
            let mut button = DesktopButton::script_from_value(vm, template);
            let shader = button.draw_bg.draw_vars.shader_id_in(vm);
            assert_eq!((button.walk.width, button.walk.height), (Size::Fixed(16.0), Size::Fixed(14.0)));
            assert_eq!(button.walk.margin.left, gap, "{name}");
            let errors = vm.take_errors();
            assert!(errors.is_empty() && shader.is_some(), "{name}: {errors:?}");
        }
    });
}
