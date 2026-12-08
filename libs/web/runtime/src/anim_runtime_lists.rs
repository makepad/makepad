//! Match the cascaded behavior/composition list to the transition or animation
//! list, repeating short lists and using the initial value for an unset list.

use crate::anim_extra::CompositeOp;
use makepad_web_css::{AnimProps, AnimationComposition, TransitionBehavior};

fn item<T: Copy + Default>(values: &[T], index: usize) -> T {
    match values.len() {
        0 => T::default(),
        len => values[index % len],
    }
}

pub(super) fn composition(style: &AnimProps, index: usize) -> CompositeOp {
    match item(&style.animation_composition, index) {
        AnimationComposition::Replace => CompositeOp::Replace,
        AnimationComposition::Add => CompositeOp::Add,
        AnimationComposition::Accumulate => CompositeOp::Accumulate,
    }
}

pub(super) fn allows_discrete(style: &AnimProps, index: usize) -> bool {
    item(&style.transition_behavior, index) == TransitionBehavior::AllowDiscrete
}

#[cfg(test)]
mod tests {
    use crate::{PageSession, RuntimeEvent};
    use makepad_web_net::MockTransport;
    use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};

    #[test]
    fn stylesheet_composition_and_transition_behavior_drive_sampling() {
        let mut page = PageSession::with_transport(Size::new(200., 100.), Default::default(), MockTransport::default());
        let html = r#"<!doctype html><style>
            @keyframes offset { from { left: 3px } to { left: 3px } }
            #a { position: relative; left: 20px; animation: offset 1s linear both paused;
                 animation-composition: add !important }
            #b { border-left-style: solid; transition: border-left-style 10s linear allow-discrete }
        </style><div id="a" style="animation-composition: replace"></div><div id="b"></div>"#;
        page.handle_command(PageCommand::LoadHtml { base_url: "about:blank".into(), html: html.into() }, &mut FixedTextMeasurer);
        let source = r#"const a = document.getElementById('a'), b = document.getElementById('b');
            const left = getComputedStyle(a).left;
            getComputedStyle(b).borderLeftStyle;
            b.style.borderLeftStyle = 'dotted';
            const old = getComputedStyle(b).borderLeftStyle;
            const changes = b.getAnimations();
            if (changes.length) changes[0].currentTime = 6000;
            [left, old, changes.length, getComputedStyle(b).borderLeftStyle].join('|')"#;
        let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
        let result = events.into_iter().find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { ok: true, value, .. }) => Some(value),
            _ => None,
        });
        assert_eq!(result.as_deref(), Some("23px|solid|1|dotted"));
    }
}
