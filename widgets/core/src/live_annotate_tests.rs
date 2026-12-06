    use super::*;
    use crate::makepad_micro_serde::{DeJson, JsonValue};
    use std::sync::Mutex;

    /// Serialize tests that temporarily override `MAKEPAD_LIVE_EDITS_DIR`.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct TempEnvDir {
        dir: PathBuf,
        prev: Option<std::ffi::OsString>,
    }

    impl TempEnvDir {
        fn new(tag: &str) -> Self {
            let seq = unix_now_ms();
            let dir = std::env::temp_dir().join(format!(
                "makepad-live-annotate-{tag}-{}-{seq}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let prev = std::env::var_os(LIVE_EDITS_DIR_ENV);
            std::env::set_var(LIVE_EDITS_DIR_ENV, &dir);
            Self { dir, prev }
        }
    }

    impl Drop for TempEnvDir {
        fn drop(&mut self) {
            match &self.prev {
                Some(v) => std::env::set_var(LIVE_EDITS_DIR_ENV, v),
                None => std::env::remove_var(LIVE_EDITS_DIR_ENV),
            }
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn annotation_burn_in_produces_valid_png_with_amber_markers() {
        let w = 320u32;
        let h = 200u32;
        let mut base_rgba = vec![0u8; (w as usize) * (h as usize) * 4];
        for px in base_rgba.chunks_exact_mut(4) {
            px.copy_from_slice(&[30, 34, 42, 255]);
        }
        let base_png = Cx::encode_rgba_as_png(w, h, &base_rgba).unwrap();

        let annotations = vec![
            LiveAnnotationItem {
                num: 1,
                x: 40.0,
                y: 36.0,
                w: 100.0,
                h: 48.0,
                widget_path: "root.toolbar.save".into(),
                widget_text: "Save".into(),
                comment: "Align vertically".into(),
            },
            LiveAnnotationItem {
                num: 2,
                x: 180.0,
                y: 90.0,
                w: 96.0,
                h: 54.0,
                widget_path: "".into(),
                widget_text: "".into(),
                comment: "Tighten spacing".into(),
            },
        ];

        let burned_png =
            burn_annotations_onto_png(&base_png, dvec2(w as f64, h as f64), &annotations).unwrap();
        assert!(
            burned_png.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]),
            "burned output must have a valid PNG signature"
        );

        let (out_w, out_h, out_rgba) = decode_png_rgba(&burned_png).unwrap();
        assert_eq!((out_w, out_h), (w, h));

        let pixel = |x: u32, y: u32| -> [u8; 4] {
            let i = ((y as usize) * (out_w as usize) + (x as usize)) * 4;
            [out_rgba[i], out_rgba[i + 1], out_rgba[i + 2], out_rgba[i + 3]]
        };

        // Top outline of box #1 and box #2 must carry crisp amber pixels.
        assert_eq!(pixel(90, 36), AMBER_RGBA, "box #1 top stroke must be amber");
        assert_eq!(pixel(220, 90), AMBER_RGBA, "box #2 top stroke must be amber");

        // Unannotated corner remains untouched.
        assert_eq!(pixel(2, 2), [30, 34, 42, 255]);

        // Inside badge #1 (above box #1 top-left), both amber fill and dark bitmap glyph ink appear.
        let mut badge_amber = 0usize;
        let mut badge_ink = 0usize;
        for y in 20..36 {
            for x in 40..62 {
                let p = pixel(x, y);
                if p == AMBER_RGBA {
                    badge_amber += 1;
                } else if p == DARK_INK_RGBA {
                    badge_ink += 1;
                }
            }
        }
        assert!(badge_amber > 30, "expected filled amber badge pixels, got {badge_amber}");
        assert!(badge_ink > 10, "expected dark 5x7 digit glyph pixels, got {badge_ink}");

        // HiDPI (2x): logical (40, 36) maps onto pixel (80, 72).
        let hi_rgba = vec![30u8; (w as usize * 2) * (h as usize * 2) * 4];
        let hi_png = Cx::encode_rgba_as_png(w * 2, h * 2, &hi_rgba).unwrap();
        let hi_burned =
            burn_annotations_onto_png(&hi_png, dvec2(w as f64, h as f64), &annotations[..1])
                .unwrap();
        let (hw, hh, hrgba) = decode_png_rgba(&hi_burned).unwrap();
        assert_eq!((hw, hh), (w * 2, h * 2));
        let idx = (72 * (hw as usize) + 180) * 4;
        assert_eq!(&hrgba[idx..idx + 4], &AMBER_RGBA, "2x HiDPI box stroke must scale cleanly");
    }

    #[test]
    fn live_edit_package_writes_atomically_with_schema_fields() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let env_dir = TempEnvDir::new("pkg");
        assert_eq!(live_edits_dir(), env_dir.dir);

        let png = Cx::encode_rgba_as_png(16, 12, &[40; 16 * 12 * 4]).unwrap();
        let (id, at_ms) = next_live_edit_id();
        let pkg = LiveEditPackage {
            id: id.clone(),
            app: "sample-app".into(),
            pid: std::process::id(),
            window_title: "Sample Window".into(),
            source: "local".into(),
            mode: LIVE_EDIT_MODE_LIVE_EDIT.into(),
            from_member: None,
            session_id: None,
            note: "Tighten readout alignment".into(),
            image_png: String::new(),
            annotations: vec![LiveAnnotationItem {
                num: 1,
                x: 120.0,
                y: 84.0,
                w: 210.0,
                h: 36.0,
                widget_path: "body.header.readout".into(),
                widget_text: "42.0 mm".into(),
                comment: "Center vertically".into(),
            }],
            at_ms,
        };

        let (png_path, json_path) = write_live_edit_package(&live_edits_dir(), &pkg, &png).unwrap();
        assert!(png_path.is_file(), "png must exist at {}", png_path.display());
        assert!(json_path.is_file(), "json must exist at {}", json_path.display());

        // No leftover `.tmp` files after atomic renames.
        let leftovers: Vec<_> = std::fs::read_dir(&env_dir.dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "leftover tmp files found: {leftovers:?}");

        let raw_json = std::fs::read_to_string(&json_path).unwrap();
        let parsed = JsonValue::deserialize_json(&raw_json).expect("valid JSON");
        let JsonValue::Object(map) = parsed else {
            panic!("expected root JSON object, got {parsed:?}");
        };
        assert_eq!(map.get("id"), Some(&JsonValue::String(id)));
        assert_eq!(map.get("app"), Some(&JsonValue::String("sample-app".into())));
        assert_eq!(map.get("pid"), Some(&JsonValue::U64(std::process::id() as u64)));
        assert_eq!(map.get("window_title"), Some(&JsonValue::String("Sample Window".into())));
        assert_eq!(map.get("source"), Some(&JsonValue::String("local".into())));
        assert_eq!(map.get("mode"), Some(&JsonValue::String("live_edit".into())));
        assert_eq!(map.get("from_member"), Some(&JsonValue::Null));
        assert_eq!(map.get("session_id"), Some(&JsonValue::Null));
        assert_eq!(map.get("note"), Some(&JsonValue::String("Tighten readout alignment".into())));
        assert_eq!(
            map.get("image_png"),
            Some(&JsonValue::String(png_path.to_string_lossy().into_owned()))
        );
        assert_eq!(map.get("at_ms"), Some(&JsonValue::U64(at_ms)));

        let Some(JsonValue::Array(anns)) = map.get("annotations") else {
            panic!("expected annotations array");
        };
        assert_eq!(anns.len(), 1);
        let JsonValue::Object(ann0) = &anns[0] else {
            panic!("expected annotation object");
        };
        assert_eq!(ann0.get("num"), Some(&JsonValue::U64(1)));
        assert_eq!(ann0.get("widget_path"), Some(&JsonValue::String("body.header.readout".into())));
        assert_eq!(ann0.get("widget_text"), Some(&JsonValue::String("42.0 mm".into())));
        assert_eq!(ann0.get("comment"), Some(&JsonValue::String("Center vertically".into())));
        assert!(ann0.contains_key("x") && ann0.contains_key("y") && ann0.contains_key("w") && ann0.contains_key("h"));
    }

    #[test]
    fn live_edit_mode_serializes_and_defaults_backwards_compatibly() {
        let proto_pkg = LiveEditPackage {
            id: "LE-200".into(),
            app: "sample-app".into(),
            pid: 42,
            window_title: "Sample".into(),
            source: "local".into(),
            mode: LIVE_EDIT_MODE_PROTOTYPE.into(),
            from_member: None,
            session_id: None,
            note: "Explore compact toolbar density".into(),
            image_png: "/tmp/LE-200.png".into(),
            annotations: vec![],
            at_ms: 1_796_120_000_000,
        };
        let proto_json = proto_pkg.to_json();
        let roundtripped = LiveEditPackage::from_json(&proto_json).expect("prototype json parses");
        assert_eq!(roundtripped.mode, "prototype");
        assert_eq!(roundtripped.note, "Explore compact toolbar density");

        // Empty mode serializes cleanly as default `"live_edit"`.
        let mut empty_mode_pkg = proto_pkg.clone();
        empty_mode_pkg.mode = String::new();
        let empty_json = empty_mode_pkg.to_json();
        assert!(empty_json.contains("\"mode\":\"live_edit\""), "{empty_json}");
        let parsed_default = LiveEditPackage::from_json(&empty_json).expect("default mode parses");
        assert_eq!(parsed_default.mode, "live_edit");

        // Legacy payload omitting `"mode"` entirely deserializes with default `"live_edit"`.
        let legacy_json = r#"{
            "id":"LE-199",
            "app":"sample-app",
            "pid":42,
            "window_title":"Legacy",
            "source":"local",
            "from_member":null,
            "session_id":null,
            "note":"Keep backwards compatibility",
            "image_png":"/tmp/LE-199.png",
            "annotations":[],
            "at_ms":1796120000000
        }"#;
        let legacy = LiveEditPackage::from_json(legacy_json).expect("legacy json without mode parses");
        assert_eq!(legacy.id, "LE-199");
        assert_eq!(legacy.mode, "live_edit");
        assert_eq!(legacy.note, "Keep backwards compatibility");
    }

    #[test]
    fn app_status_parses_details_legacy_files_staleness_and_precedence() {
        assert_eq!(sanitize_app_slug("sample-app"), "sample-app");
        assert_eq!(sanitize_app_slug("My Sample / App v2!"), "my-sample-app-v2");
        assert_eq!(sanitize_app_slug("../.."), "app");
        assert_eq!(format_elapsed_secs(12), "12s");
        assert_eq!(format_elapsed_secs(444), "7m 24s");

        let dir = std::env::temp_dir().join(format!(
            "makepad-live-annotate-appstatus-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let now_ms: u64 = 1_796_200_000_000;
        let app_file = app_status_path(&dir, "sample-app");
        let edit_file = dir.join("LE-300.status.json");

        // 1. Extended `app-<slug>.status.json` with optional `"details"` array parses cleanly.
        std::fs::write(
            &app_file,
            format!(
                r#"{{"state":"working","mode":"implement","note":"Implementing changes","details":["lane-a \u00b7 layout pass \u00b7 testing","lane-b \u00b7 header polish \u00b7 editing","","lane-c \u00b7 shader check \u00b7 verifying"],"started_ms":{},"at_ms":{}}}"#,
                now_ms - 4_000,
                now_ms - 1_000,
            ),
        )
        .unwrap();
        let (app_status, app_mtime) =
            read_fresh_status_file(&app_file, now_ms).expect("fresh app status");
        assert_eq!(app_status.state, LiveEditStatusState::Working);
        assert_eq!(app_status.mode, LiveEditMode::Implement);
        assert_eq!(app_status.note, "Implementing changes");
        assert_eq!(
            app_status.details,
            vec![
                "lane-a \u{b7} layout pass \u{b7} testing".to_string(),
                "lane-b \u{b7} header polish \u{b7} editing".to_string(),
                "lane-c \u{b7} shader check \u{b7} verifying".to_string(),
            ]
        );

        // 2. Legacy status file omitting `"details"` and using `"queued"` / `"failed"` / `"idle"`.
        let legacy_queued = parse_status_json(
            r#"{"state":"queued","mode":"prototype","note":"Queued draft","since_ms":1000}"#,
        )
        .expect("legacy queued parses");
        assert_eq!(legacy_queued.state, LiveEditStatusState::Working);
        assert_eq!(legacy_queued.mode, LiveEditMode::Prototype);
        assert!(legacy_queued.details.is_empty());

        let legacy_failed =
            parse_status_json(r#"{"state":"failed","note":"Build failed","at_ms":2000}"#)
                .expect("failed parses");
        assert_eq!(legacy_failed.state, LiveEditStatusState::Error);
        assert!(legacy_failed.details.is_empty());

        assert!(
            parse_status_json(r#"{"state":"idle","at_ms":3000}"#).is_none(),
            "idle clears active status"
        );

        // 3. Staleness cutoffs: working > 1800s, done > 6s, error > 8s are ignored.
        let stale_working = LiveEditStatus {
            state: LiveEditStatusState::Working,
            mode: LiveEditMode::LiveEdit,
            note: "Old working task".into(),
            tasks: Vec::new(),
            details: Vec::new(),
            started_ms: now_ms - 1_900_000,
            at_ms: now_ms - 1_801_000,
            since_ms: now_ms - 1_801_000,
        };
        assert!(is_status_stale(&stale_working, now_ms, None));

        let stale_done = LiveEditStatus {
            state: LiveEditStatusState::Done,
            mode: LiveEditMode::LiveEdit,
            note: "Updated live".into(),
            tasks: Vec::new(),
            details: Vec::new(),
            started_ms: now_ms - 10_000,
            at_ms: now_ms - 6_500,
            since_ms: now_ms - 6_500,
        };
        assert!(is_status_stale(&stale_done, now_ms, None));

        let stale_error = LiveEditStatus {
            state: LiveEditStatusState::Error,
            mode: LiveEditMode::LiveEdit,
            note: "Failed".into(),
            tasks: Vec::new(),
            details: Vec::new(),
            started_ms: now_ms - 12_000,
            at_ms: now_ms - 8_500,
            since_ms: now_ms - 8_500,
        };
        assert!(is_status_stale(&stale_error, now_ms, None));

        // 4. Precedence: when both `<id>.status.json` and `app-<slug>.status.json`
        // are fresh, whichever carries the newer `at_ms` wins.
        std::fs::write(
            &edit_file,
            format!(
                r#"{{"state":"working","mode":"live_edit","note":"Per-edit newer","started_ms":{},"at_ms":{}}}"#,
                now_ms - 3_000,
                now_ms - 200,
            ),
        )
        .unwrap();
        let (edit_status, edit_mtime) =
            read_fresh_status_file(&edit_file, now_ms).expect("fresh per-edit status");

        let (src, chosen, _) = resolve_preferred_status(
            Some((&edit_status, edit_mtime)),
            Some((&app_status, app_mtime)),
            now_ms,
        )
        .expect("preferred status");
        assert_eq!(src, StatusSource::PerEdit);
        assert_eq!(chosen.note, "Per-edit newer");

        let newer_app = LiveEditStatus {
            state: LiveEditStatusState::Working,
            mode: LiveEditMode::Prototype,
            note: "Per-app even newer".into(),
            tasks: Vec::new(),
            details: vec!["detail 1".into()],
            started_ms: now_ms - 2_000,
            at_ms: now_ms - 50,
            since_ms: now_ms - 50,
        };
        let (src2, chosen2, _) = resolve_preferred_status(
            Some((&edit_status, edit_mtime)),
            Some((&newer_app, Some(now_ms - 50))),
            now_ms,
        )
        .expect("preferred status");
        assert_eq!(src2, StatusSource::PerApp);
        assert_eq!(chosen2.note, "Per-app even newer");
        assert_eq!(chosen2.details, vec!["detail 1".to_string()]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn steering_submission_writes_atomic_st_json_and_star_hit_toggles_popover() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let env_dir = TempEnvDir::new("steer");
        let mut cx = crate::checkout_test_cx();
        let widget = cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, { mod.widgets.LiveAnnotate{} });
            WidgetRef::script_from_value(vm, value)
        });
        let mut overlay = widget
            .borrow_mut::<LiveAnnotate>()
            .expect("registered LiveAnnotate widget");

        // Verify exact 24x24 star hit rect placement on macOS-style and Windows-style captions.
        let mac_rect = place_star_hit_rect(
            dvec2(900.0, 600.0),
            Rect { pos: dvec2(0.0, 0.0), size: dvec2(900.0, 28.0) },
            Rect { pos: dvec2(7.0, 6.0), size: dvec2(54.0, 16.0) },
        );
        assert_eq!(mac_rect.size, dvec2(24.0, 24.0));
        assert_eq!(mac_rect.pos.x + 12.0 + 7.0, 900.0 - 12.0);
        assert_eq!(mac_rect.pos.y + 12.0, 14.0);

        let win_rect = place_star_hit_rect(
            dvec2(800.0, 600.0),
            Rect { pos: dvec2(0.0, 0.0), size: dvec2(800.0, 29.0) },
            Rect { pos: dvec2(662.0, 0.0), size: dvec2(138.0, 29.0) },
        );
        assert_eq!(win_rect.size, dvec2(24.0, 24.0));
        assert_eq!(win_rect.pos.x + 12.0 + 7.0, 662.0 - 8.0);

        // Zero idle overhead when closed and no fresh status exists.
        overlay.set_caption_geometry(
            dvec2(900.0, 600.0),
            Rect { pos: dvec2(0.0, 0.0), size: dvec2(900.0, 28.0) },
            Rect::default(),
        );
        overlay.window_title = "Sample App".into();
        let now_ms = unix_now_ms();
        assert!(!overlay.sync_status_files_once(&mut cx, &env_dir.dir, "sample-app", now_ms));
        assert!(!overlay.is_active());
        assert!(!overlay.is_ai_popover_open());
        assert!(!overlay.needs_background_events());
        assert!(!overlay.owns_pointer(mac_rect.pos + dvec2(12.0, 12.0)));
        assert!(overlay.popover_timer.is_empty());
        assert!(overlay.overlay_list.is_none());

        // Write a fresh `app-sample-app.status.json` with details -> star hit target arms,
        // still zero UI timers while popover is closed.
        let app_file = app_status_path(&env_dir.dir, "sample-app");
        std::fs::write(
            &app_file,
            format!(
                r#"{{"state":"working","mode":"implement","note":"Polishing layout","details":["step 1 \u00b7 editing","step 2 \u00b7 testing"],"started_ms":{},"at_ms":{}}}"#,
                now_ms.saturating_sub(5_000),
                now_ms,
            ),
        )
        .unwrap();
        assert!(overlay.sync_status_files_once(&mut cx, &env_dir.dir, "sample-app", now_ms));
        assert!(overlay.owns_pointer(mac_rect.pos + dvec2(12.0, 12.0)));
        assert!(!overlay.is_ai_popover_open());
        assert!(overlay.popover_timer.is_empty(), "no UI timer while popover is closed");

        // Clicking the 24x24 star hit rect opens the AI popover cleanly.
        let click_star = Event::MouseDown(MouseDownEvent {
            button: MouseButton::PRIMARY,
            abs: mac_rect.pos + dvec2(12.0, 12.0),
            window_id: WindowId(0, 0),
            modifiers: KeyModifiers::default(),
            time: 1.0,
            handled: std::cell::Cell::new(Area::Empty),
        });
        assert!(overlay.intercept_event(&mut cx, &click_star, &mut Scope::empty()));
        assert!(overlay.is_ai_popover_open());
        assert!(!overlay.popover_timer.is_empty());

        assert_eq!(overlay.shown_tasks.len(), 2, "legacy details fill two rows");
        assert_eq!(overlay.shown_tasks[0].title, "step 1 · editing");
        assert!(overlay.shown_tasks[0].id.is_empty(), "legacy text has no target id");

        // Submit an inline steering note -> atomically writes `ST-<at_ms>.json` with `mode: "steer"`.
        let st_path = overlay
            .submit_steering_note(&mut cx, "  Also tighten right padding by 4pt  ")
            .expect("steering note written");
        let fname = st_path.file_name().unwrap().to_string_lossy();
        assert!(fname.starts_with("ST-") && fname.ends_with(".json"), "{fname}");

        let raw = std::fs::read_to_string(&st_path).unwrap();
        let parsed = JsonValue::deserialize_json(&raw).expect("valid steering JSON");
        let JsonValue::Object(map) = parsed else {
            panic!("expected JSON object, got {parsed:?}");
        };
        assert_eq!(map.get("mode"), Some(&JsonValue::String("steer".into())));
        assert_eq!(
            map.get("note"),
            Some(&JsonValue::String("Also tighten right padding by 4pt".into()))
        );
        assert_eq!(map.get("source"), Some(&JsonValue::String("local".into())));
        assert_eq!(map.get("window_title"), Some(&JsonValue::String("Sample App".into())));
        assert_eq!(map.get("annotations"), Some(&JsonValue::Array(vec![])));
        assert!(matches!(map.get("at_ms"), Some(JsonValue::U64(ts)) if *ts > 0));
        let roundtrip = SteeringPackage::from_json(&raw).expect("roundtrip steering json");
        assert_eq!(map.get("target_id"), Some(&JsonValue::Null));
        assert_eq!(map.get("target_title"), Some(&JsonValue::Null));
        assert_eq!(roundtrip.mode, "steer");
        assert_eq!(roundtrip.note, "Also tighten right padding by 4pt");

        // Empty steering note writes nothing.
        assert!(overlay.submit_steering_note(&mut cx, "   ").is_none());

        // Clicking the star again closes the popover and stops its timer.
        assert!(overlay.intercept_event(&mut cx, &click_star, &mut Scope::empty()));
        assert!(!overlay.is_ai_popover_open());
        assert!(overlay.popover_timer.is_empty());
    }

    #[test]
    fn submitted_tasks_are_immediate_and_row_clicks_target_the_right_request() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let env = TempEnvDir::new("task-rows");
        let mut cx = crate::checkout_test_cx();
        let widget = cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, { mod.widgets.LiveAnnotate{} });
            WidgetRef::script_from_value(vm, value)
        });
        let mut overlay = widget.borrow_mut::<LiveAnnotate>().unwrap();
        overlay.window_title = "Sample".into();
        overlay.window_size = dvec2(16.0, 16.0);
        overlay.general_note = "Keep the title".into();
        overlay.submit_live_edit(&mut cx);
        overlay.pins.push(DraftPin {
            rect: Rect::default(),
            widget_path: String::new(),
            widget_text: String::new(),
            comment: "Align the handle".into(),
        });
        overlay.submit_live_edit(&mut cx);
        // No poll, delay, or worker completion between submit and opening the list.
        overlay.open_ai_popover(&mut cx);
        assert_eq!(overlay.shown_tasks.len(), 2);
        let pending = overlay.shown_tasks[0].clone();
        assert_eq!(pending.title, "Align the handle");
        assert_eq!(pending.state, LiveEditTaskState::Queued);
        assert_eq!(pending.detail, "Queued · waiting for AI");
        assert_eq!(overlay.shown_tasks[1].title, "Keep the title");

        // Join only our fixture's two writes before touching the files.
        for (_, rx) in overlay.pending_live_edits.drain(..) {
            rx.recv().unwrap().unwrap();
        }
        let app = effective_app_slug(&overlay.window_title);
        let now = unix_now_ms().max(pending.at_ms);
        let app_path = app_status_path(&env.dir, &app);
        let app_json = format!(
            r#"{{"state":"working","tasks":[{{"id":"{}","title":"Align the handle","status":"working","detail":"Adjusting padding","at_ms":{now}}}],"details":["fallback"],"at_ms":{now}}}"#,
            pending.id,
        );
        atomic_write(&app_path, app_json.as_bytes()).unwrap();
        let other_id = overlay.shown_tasks[1].id.clone();
        let per_edit = env.dir.join(format!("{other_id}.status.json"));
        atomic_write(
            &per_edit,
            format!(r#"{{"state":"working","note":"Inspecting title","at_ms":{}}}"#, now - 1).as_bytes(),
        )
        .unwrap();
        overlay.sync_status_files_once(&mut cx, &env.dir, &app, now);
        assert_eq!(overlay.shown_tasks.len(), 2, "agent rows replace matching placeholders");
        assert_eq!(overlay.shown_tasks[0].detail, "Adjusting padding");
        assert_eq!(overlay.shown_tasks[1].detail, "Inspecting title");

        // Lay out the real Splash card, then deliver presses to its actual row and button.
        let size = dvec2(560.0, 400.0);
        let pass = DrawPass::new(&mut cx);
        pass.set_size(&mut cx, size);
        let mut body = DrawList2d::new(&mut cx);
        {
            let event = DrawEvent::default();
            let mut draw = crate::makepad_draw::cx_draw::CxDraw::new(&mut cx, &event);
            let mut cx2d = Cx2d::new(&mut draw);
            cx2d.begin_pass(&pass, None);
            body.begin_always(&mut cx2d);
            cx2d.begin_root_turtle(size, Layout::flow_down());
            overlay.draw_ai_popover(
                &mut cx2d,
                Rect {
                    pos: dvec2(0.0, 0.0),
                    size,
                },
            );
            cx2d.end_pass_sized_turtle();
            body.end(&mut cx2d);
            cx2d.end_pass(&pass);
        }
        let row = overlay.view.view(&cx, ids!(ai_popover.task_list.task0));
        let copy = row.label(&cx, ids!(task_copy.task_title)).area().rect(&cx);
        let cancel = row.button(&cx, ids!(task_cancel)).area().rect(&cx);
        assert!(
            copy.size.x > 0. && cancel.size.x > 0.,
            "the row and its cancel button have hit areas"
        );
        let click = |overlay: &mut LiveAnnotate, cx: &mut Cx, rect: Rect| {
            let abs = rect.pos + rect.size * 0.5;
            let window_id = WindowId(0, 0);
            let button = MouseButton::PRIMARY;
            cx.fingers.first_mouse_button = Some((button, window_id));
            for event in [
                Event::MouseDown(MouseDownEvent {
                    abs,
                    button,
                    window_id,
                    modifiers: KeyModifiers::default(),
                    time: 1.0,
                    handled: std::cell::Cell::new(Area::Empty),
                }),
                Event::MouseUp(MouseUpEvent {
                    abs,
                    button,
                    window_id,
                    modifiers: KeyModifiers::default(),
                    time: 1.05,
                }),
            ] {
                assert!(overlay.intercept_event(cx, &event, &mut Scope::empty()));
            }
            cx.fingers = Default::default();
        };
        let input = overlay.view.text_input(&cx, ids!(ai_popover.steer_row.steer_input));
        click(&mut overlay, &mut cx, copy);
        assert_eq!(input.empty_text(), "Steer 'Align the handle'... (Enter)");
        let st = overlay.submit_steering_note(&mut cx, "Keep the width").unwrap();
        let command = SteeringPackage::from_json(&std::fs::read_to_string(st).unwrap()).unwrap();
        assert_eq!(command.target_id.as_ref(), Some(&pending.id));
        assert_eq!(command.target_title.as_ref(), Some(&pending.title));
        click(&mut overlay, &mut cx, copy);
        assert_eq!(input.empty_text(), "Send extra steering... (Enter)");
        click(&mut overlay, &mut cx, cancel);
        let cancelling = &overlay.shown_tasks[0];
        assert_eq!(cancelling.state, LiveEditTaskState::Cancelling);
        assert_eq!(cancelling.detail, "Cancelling...");
        assert_eq!(overlay.shown_tasks[1].state, LiveEditTaskState::Working);
        let ca = env.dir.join(format!("CA-{}.json", cancelling.at_ms));
        let command = SteeringPackage::from_json(&std::fs::read_to_string(ca).unwrap()).unwrap();
        assert_eq!(command.mode, "cancel");
        assert_eq!(command.target_id.as_ref(), Some(&pending.id));
        assert_eq!(command.target_title.as_ref(), Some(&pending.title));
        assert!(overlay.selected_task.is_none(), "cancel does not select the row");
        assert!(!row.button(&cx, ids!(task_cancel)).visible());
        assert_eq!(
            overlay.view.label(&cx, ids!(ai_popover.popover_feedback)).text(),
            "Cancel sent"
        );
        assert!(!std::fs::read_dir(&env.dir)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().ends_with(".tmp")));
        let completed = unix_now_ms().max(command.at_ms) + 1;
        let done = format!(r#"{{"state":"done","note":"Updated","at_ms":{completed}}}"#);
        atomic_write(&env.dir.join(format!("{}.status.json", pending.id)), done.as_bytes()).unwrap();
        let mut cache = TaskFileCache::default();
        let snapshot = cache.poll(std::slice::from_ref(&app_path), completed).unwrap();
        overlay.apply_snapshot(snapshot, completed);
        assert_eq!(
            overlay.tasks(completed).find(|t| t.id == pending.id).unwrap().state,
            LiveEditTaskState::Done
        );
        assert!(
            cache.poll(&[app_path], completed + 100).is_none(),
            "unchanged poll produces no snapshot"
        );
        overlay.close_ai_popover(&mut cx);
    }

    #[test]
    fn overlay_and_ai_star_shaders_compile() {
        let mut cx = crate::checkout_test_cx();
        cx.with_vm(|vm| {
            for (name, type_id) in [
                ("DrawAnnotateBox", DrawAnnotateBox::script_type_id_static()),
                ("DrawAiStar", DrawAiStar::script_type_id_static()),
            ] {
                let shader = vm
                    .heap()
                    .type_default_for_id(type_id)
                    .unwrap_or_else(|| panic!("{name} type default shader must be registered"));
                let shader_val = ScriptValue::from(shader);
                let value = crate::script_eval!(vm, {
                    mod.shader.test_compile_draw_source(#(shader_val), "glsl", false)
                });
                let text = vm
                    .heap()
                    .string_with(value, |_heap, text| text.to_string())
                    .expect("shader compiler answers with source");
                assert!(!text.starts_with("ERRORS:"), "{name} shader failed to compile: {text}");
                assert!(text.contains("void main"), "{name} shader must emit valid GLSL: {text}");
            }
        });
    }

    #[test]
    fn escape_cancels_overlay_without_writing_files() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let env_dir = TempEnvDir::new("esc");
        let mut cx = crate::checkout_test_cx();
        let widget = cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, { mod.widgets.LiveAnnotate{} });
            WidgetRef::script_from_value(vm, value)
        });
        let mut overlay = widget
            .borrow_mut::<LiveAnnotate>()
            .expect("registered LiveAnnotate widget");

        // Idle state: zero input interception.
        let esc_event = Event::KeyDown(KeyEvent {
            key_code: KeyCode::Escape,
            is_repeat: false,
            modifiers: KeyModifiers::default(),
            time: 0.0,
        });
        assert!(!overlay.is_active());
        assert!(!overlay.intercept_event(&mut cx, &esc_event, &mut Scope::empty()));

        // Open, add a box & note, then press Escape.
        overlay.open(&mut cx, "Sample", 2.0, dvec2(800.0, 600.0));
        assert!(overlay.is_active());
        overlay.add_pin(
            &mut cx,
            Rect {
                pos: dvec2(50.0, 60.0),
                size: dvec2(120.0, 40.0),
            },
        );
        overlay.general_note = "Draft note that must not be written".into();

        assert!(
            overlay.intercept_event(&mut cx, &esc_event, &mut Scope::empty()),
            "Escape must be consumed while overlay is active"
        );
        assert!(!overlay.is_active(), "Escape must dismiss the overlay");
        assert!(overlay.pins.is_empty(), "Escape must clear draft pins");
        assert!(!overlay.is_ai_popover_open(), "Escape must not open the AI popover");

        let entries: Vec<_> = std::fs::read_dir(&env_dir.dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert!(entries.is_empty(), "Escape must not write any files: {entries:?}");
    }
