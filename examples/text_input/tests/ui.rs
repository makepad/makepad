use makepad_test::{makepad_test, run_with_config, Role, Selector, TestApp, TestConfig, TestError};
use std::fs;

#[makepad_test]
fn fill_clear_and_submit_singleline_input(app: TestApp) {
    app.locator(Selector::id("input_singleline"))
        .wait_visible()
        .fill("hello")
        .wait_value("hello")
        .clear()
        .wait_value("")
        .fill("hello")
        .wait_value("hello");
    app.press_return();
    app.locator(Selector::id("status_label"))
        .wait_text("Returned from singleline: \"hello\"");
    app.wait_for_log_contains("Returned from singleline: \"hello\"");
}

/// A vertical strip through the field's top border and fill, at three quarters of its width
/// (clear of the caret and the placeholder), as RGB in device pixels.
fn focus_look_strip(app: &TestApp) -> Vec<[u8; 3]> {
    let window = app.locator(Selector::role(Role::Window)).snapshot();
    let field = app.locator(Selector::id("input_focus_look")).snapshot();
    let frame = app.grab_rgba();
    let scale = frame.width as f64 / window.width().max(1) as f64;
    let x = ((field.x() as f64 + field.width() as f64 * 0.75) * scale) as usize;
    let top = (field.y() as f64 * scale) as usize;
    (top.saturating_sub(2)..top + (6.0 * scale) as usize).map(|y| {
        let p = (y * frame.width as usize + x) * 4;
        [frame.rgba[p], frame.rgba[p + 1], frame.rgba[p + 2]]
    }).collect()
}

/// The strip once two grabs in a row agree: the hover and focus animations have run.
fn settled_strip(app: &TestApp) -> Vec<[u8; 3]> {
    let mut last = focus_look_strip(app);
    app.wait_until(|| {
        let next = focus_look_strip(app);
        let settled = next == last;
        last = next;
        (!settled).then(|| "the field's look is still changing".into())
    });
    last
}

/// Once clicked, a field keeps its focus look while the pointer comes and goes. Hover was mixed
/// over focus, so a field whose hover and focus looks differ (Town's message box) went to its
/// hover look under the pointer after the click, and back to focus when the pointer left.
#[makepad_test]
fn focused_input_keeps_its_focus_look_under_the_pointer(app: TestApp) {
    let field = app.locator(Selector::id("input_focus_look")).wait_visible();
    let node = field.snapshot();
    let (x, y, w, h) = (node.x() as f64, node.y() as f64, node.width() as f64, node.height() as f64);
    let over = (x + w / 2.0, y + h / 2.0);
    // Above the field, on its label's row: no other field there.
    let away = (x + w * 0.75, y - 30.0);
    app.move_to(away.0, away.1);
    let rest = settled_strip(&app);
    let field = field.click_at_center();
    app.wait_until(|| (!field.snapshot().states.contains(makepad_test::States::FOCUSED)).then(|| "the field takes the focus".into()));
    let clicked = settled_strip(&app);
    app.move_to(away.0, away.1);
    let left = settled_strip(&app);
    app.move_to(over.0, over.1);
    let back = settled_strip(&app);
    assert_ne!(left, rest, "the focused field shows its focus look");
    assert_eq!(clicked, left, "the pointer still over the field after the click leaves the focus look as it is");
    assert_eq!(back, left, "the pointer coming back over the focused field leaves the focus look as it is");
}

#[makepad_test]
fn waits_for_visible_inputs(app: TestApp) {
    app.locator(Selector::id("input_email")).wait_visible();
}

#[makepad_test]
fn missing_selector_reports_useful_error(app: TestApp) -> Result<(), TestError> {
    let err = app
        .locator(Selector::id("input_missing"))
        .try_click()
        .unwrap_err();
    assert!(err.message().contains("matched no visible widgets"), "{}", err.message());
    Ok(())
}

#[makepad_test]
fn type_selector_reports_multiple_matches(app: TestApp) -> Result<(), TestError> {
    let err = app
        .locator(Selector::widget_type("TextInput"))
        .try_click()
        .unwrap_err();
    assert!(err.message().contains("matched multiple widgets"), "{}", err.message());
    assert!(err.message().contains("text_field"), "{}", err.message());
    Ok(())
}

#[test]
fn captures_failure_artifacts() {
    let config = TestConfig::current_package(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_PKG_NAME"),
        "ui::captures_failure_artifacts",
    )
    .unwrap();
    let artifact_dir = config.artifacts_dir.clone();
    let _ = fs::remove_dir_all(&artifact_dir);

    let err = run_with_config(config, |_app| -> Result<(), TestError> {
        Err(TestError::new("intentional failure for artifact capture"))
    })
    .unwrap_err();

    assert!(
        err.message().contains("intentional failure"),
        "{}",
        err.message()
    );
    assert!(artifact_dir.join("failure.txt").exists());
    assert!(artifact_dir.join("logs.txt").exists());
    assert!(artifact_dir.join("widget-tree.txt").exists());
    assert!(artifact_dir.join("widget-snapshot.json").exists());
    assert!(artifact_dir.join("failure-screenshot.png").exists());
}
