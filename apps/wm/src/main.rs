//! wm — the desktop window manager binary: the library's `App` with the
//! default build (processes over the client hub, no linked modules, the
//! Omarchy desk, the assistant as a child process). The all-in-one
//! builds are the same `App` with another `WmBuild` (apps/apps/wm-all).

use makepad_app_wm::makepad_widgets::*;
use makepad_app_wm::App;

app_main!(
    App,
    font_set: International,
    font_assets: [
        "makepad_widgets/resources/jetbrains_mono_variable.ttf",
        "makepad_widgets/resources/NotoColorEmoji.ttf",
        INTER_FONT_ASSET,
        ROBOTO_FLEX_FONT_ASSET,
    ],
    configure: |cx: &mut Cx| {
        if makepad_app_wm::test_desk::requested() {
            cx.set_global(makepad_app_wm::test_desk::build());
        }
    }
);
