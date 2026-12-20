    use super::*;

    /// A read asked right after a copy goes out after it, so it answers with the copied text
    /// (the read used to go straight to the platform, ahead of the turn's copy).
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_clipboard_read_goes_out_after_the_copy_before_it() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.copy_to_clipboard("copied");
        let request = cx.read_clipboard();
        let ops: Vec<&CxOsOp> = cx.platform_ops.iter().filter(|op| matches!(op, CxOsOp::CopyToClipboard(_) | CxOsOp::ReadClipboard(_))).collect();
        assert!(matches!(ops.as_slice(), [CxOsOp::CopyToClipboard(w), CxOsOp::ReadClipboard(r)] if w.text == "copied" && *r == request), "{:?}", ops.iter().map(|op| op.name()).collect::<Vec<_>>());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[derive(Default)]
    struct ClipboardField {
        text: String,
        paste_request: u64,
        replies: Vec<crate::clipboard_read::ClipboardEvent>,
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn clipboard_field(text: &str) -> Cx {
        let mut cx = Cx::new(Box::new(|cx, event| match event {
            Event::TextCopy(e) => e.answer(ClipboardWrite::text(cx.global::<ClipboardField>().text.clone())),
            Event::TextCut(e) => e.answer(ClipboardWrite::text(std::mem::take(&mut cx.global::<ClipboardField>().text))),
            Event::KeyDown(e) if e.modifiers.logo && e.key_code == crate::event::KeyCode::KeyV => {
                let request = cx.read_clipboard();
                cx.global::<ClipboardField>().paste_request = request;
            }
            Event::Clipboard(reply) => {
                let field = cx.global::<ClipboardField>();
                if field.paste_request == reply.request {
                    if let Some(text) = &reply.content.text {
                        field.text.push_str(text);
                    }
                }
                field.replies.push(reply.clone());
            }
            _ => {}
        }));
        cx.global::<ClipboardField>().text = text.into();
        cx
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn clipboard_key(cx: &mut Cx, key: crate::event::KeyCode) {
        cx.hal_intake(0, makepad_hal::HalEvent::KeyDown {
            window: makepad_hal::Id::default(), key: key.to_index(), repeat: false, mods: makepad_hal::input::MOD_LOGO,
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn hal_has_clipboard_write(cx: &Cx) -> bool {
        let writer = &cx.hal.frames.w;
        writer.cmds().iter().any(|cmd| matches!(cmd.decode(writer.arena()), Some(makepad_hal::HalCmd::ClipSet { .. })))
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn remote_hal_refusal_names_the_injected_window() {
        use makepad_hal::{input, HalCmd, HalEvent, Id};
        let mut cx = Cx::new(Box::new(|cx, event| {
            if matches!(event, Event::TextInput(_) | Event::KeyDown(_)) { cx.refuse_injected_input("declined"); }
        }));
        let first = Id::new(0, 2);
        let other = Id::new(1, 4);
        cx.hal_intake(0, HalEvent::KeyDown {
            window: other, key: crate::event::KeyCode::ReturnKey.to_index(), repeat: false, mods: input::MOD_INJECTED,
        });
        for flags in [0, input::MOD_INJECTED] {
            cx.hal_intake(0, HalEvent::Text { window: first, kind: input::text::TYPED, text: b"x", flags });
        }
        let writer = &cx.hal.frames.w;
        let refusals: Vec<_> = writer.cmds().iter().filter_map(|cmd| match cmd.decode(writer.arena())? {
            HalCmd::InputRefused { window, reason } => Some((window, reason)),
            _ => None,
        }).collect();
        assert_eq!(refusals, [(other, "declined".as_bytes()), (first, "declined".as_bytes())]);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn hosted_hal_flagged_copy_keeps_the_selection_in_the_injected_clipboard() {
        use makepad_hal::{input, HalEvent, Id};
        let mut cx = clipboard_field("x");
        cx.hal_intake(0, HalEvent::KeyDown {
            window: Id::default(), key: crate::event::KeyCode::KeyC.to_index(), repeat: false,
            mods: input::MOD_CONTROL | input::MOD_INJECTED,
        });
        assert!(!hal_has_clipboard_write(&cx), "a flagged Ctrl+C wrote to the HAL clipboard");
        assert_eq!(cx.injected_clipboards.len(), 1);
        assert_eq!(cx.injected_clipboards.values().next().unwrap().text, "x");
        assert_eq!(cx.injected_by(), None, "the input scope must end with the key");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn hosted_clipboard_chords_keep_injected_and_local_replies_separate() {
        use crate::studio::{KeyCode, KeyEvent, KeyModifiers, StudioToApp};
        use crate::web_socket::TEST_CLIPBOARD_MESSAGES;
        let mut cx = clipboard_field("x");
        let window = crate::window::CxWindowPool::id_zero();
        let dispatch = |cx: &mut Cx, msgs: Vec<StudioToApp>| {
            for msg in msgs {
                cx.dispatch_studio_msg(msg, window, dvec2(0.0, 0.0));
            }
        };
        let open = || StudioToApp::InputOrigin { by: Some("watcher".into()) };
        let close = || StudioToApp::InputOrigin { by: None };
        TEST_CLIPBOARD_MESSAGES.with(|messages| messages.replace(Some(Vec::new())));
        dispatch(&mut cx, vec![open(), StudioToApp::TextCopy, close()]);
        TEST_CLIPBOARD_MESSAGES.with_borrow(|sent| assert!(sent.as_ref().unwrap().is_empty(),
            "the injected selection was sent to the host"));
        dispatch(&mut cx, vec![open(), StudioToApp::KeyDown(KeyEvent {
            key_code: KeyCode::KeyV, modifiers: KeyModifiers { logo: true, ..Default::default() }, ..Default::default()
        }), close()]);
        cx.call_next_frame_event(0.0);
        let replies = &cx.global::<ClipboardField>().replies;
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].content.text.as_deref(), Some("x"), "the watcher must get its own copy");
        cx.global::<ClipboardField>().text = "local".into();
        dispatch(&mut cx, vec![StudioToApp::TextCopy]);
        assert_eq!(TEST_CLIPBOARD_MESSAGES.with(|sent| sent.take()).unwrap(), ["local"]);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn injected_copy_leaves_the_system_clipboard_for_a_local_paste() {
        use crate::{event::KeyCode, remote::remote_input_scope_by};
        let mut cx = clipboard_field("selection");
        {
            let _sender = remote_input_scope_by(&cx, "first");
            clipboard_key(&mut cx, KeyCode::KeyC);
        }
        assert!(!hal_has_clipboard_write(&cx), "injected copy queued a system clipboard write in the HAL");
        assert!(!cx.platform_ops.iter().any(|op| matches!(op, CxOsOp::CopyToClipboard(_))),
            "injected copy queued a platform clipboard write");

        clipboard_key(&mut cx, KeyCode::KeyV);
        let request = cx.global::<ClipboardField>().paste_request;
        assert!(cx.platform_ops.contains(&CxOsOp::ReadClipboard(request)), "local paste must read the system clipboard");
        let data = makepad_hal::clipboard::ClipboardData { text: "local".into(), ..Default::default() };
        cx.hal_intake(0, makepad_hal::HalEvent::Clipboard { req: request, supported: true, content: &data.pack() });
        assert_eq!(cx.global::<ClipboardField>().text, "selectionlocal");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn injected_paste_after_local_copy_reads_an_empty_sender_clipboard() {
        let mut cx = clipboard_field("");
        cx.copy_to_clipboard("local");
        assert!(cx.platform_ops.contains(&CxOsOp::CopyToClipboard(ClipboardWrite::text("local"))));
        {
            let _sender = crate::remote::remote_input_scope_by(&cx, "first");
            clipboard_key(&mut cx, crate::event::KeyCode::KeyV);
        }
        assert!(!cx.platform_ops.iter().any(|op| matches!(op, CxOsOp::ReadClipboard(_))),
            "injected paste queued a system clipboard read");
        assert!(cx.global::<ClipboardField>().replies.is_empty(), "paste answered before the next frame");
        cx.call_next_frame_event(0.0);
        let field = cx.global::<ClipboardField>();
        assert_eq!(field.replies.len(), 1, "empty clipboard must still answer the request");
        let reply = &field.replies[0];
        assert_ne!(field.paste_request, 0);
        assert_eq!(reply.request, field.paste_request);
        let content = &reply.content;
        assert!(content.supported && content.text.is_none() && content.html.is_none() && content.markdown.is_none()
            && content.image.is_none() && content.files.is_empty(), "new sender must receive an empty clipboard");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn injected_clipboard_reads_only_return_their_senders_copy() {
        use crate::remote::remote_input_scope_by;
        let mut cx = clipboard_field("");
        let first = {
            let _sender = remote_input_scope_by(&cx, "first");
            cx.copy_to_clipboard_flavours(ClipboardWrite {
                text: "one".into(), html: Some("<b>one</b>".into()), markdown: Some("**one**".into()),
            });
            {
                let _second = remote_input_scope_by(&cx, "second");
                cx.copy_to_clipboard("two");
            }
            cx.read_clipboard()
        };
        let second = {
            let _sender = remote_input_scope_by(&cx, "second");
            let request = cx.read_clipboard();
            cx.copy_to_clipboard("three");
            request
        };
        cx.call_next_frame_event(0.0);
        let replies = &cx.global::<ClipboardField>().replies;
        assert_eq!(replies.len(), 2, "both senders must receive their own clipboard reply");
        assert_ne!(first, second);
        assert_eq!((replies[0].request, replies[1].request), (first, second));
        let one = &replies[0].content;
        assert_eq!((one.text.as_deref(), one.html.as_deref(), one.markdown.as_deref()),
            (Some("one"), Some("<b>one</b>"), Some("**one**")));
        let two = &replies[1].content;
        assert_eq!((two.text.as_deref(), two.html.as_deref(), two.markdown.as_deref()), (Some("two"), None, None));
        assert!(!cx.platform_ops.iter().any(|op| matches!(op, CxOsOp::CopyToClipboard(_) | CxOsOp::ReadClipboard(_))),
            "a sender's clipboard request reached the system clipboard queue");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn injected_cut_returns_its_text_on_the_same_senders_clipboard_paste() {
        use crate::{event::KeyCode, remote::remote_input_scope_by};
        let mut cx = clipboard_field("cut text");
        {
            let _sender = remote_input_scope_by(&cx, "first");
            clipboard_key(&mut cx, KeyCode::KeyX);
        }
        assert!(cx.global::<ClipboardField>().text.is_empty(), "cut must remove the selected text");
        {
            let _sender = remote_input_scope_by(&cx, "first");
            clipboard_key(&mut cx, KeyCode::KeyV);
        }
        cx.call_next_frame_event(0.0);
        assert_eq!(cx.global::<ClipboardField>().text, "cut text", "paste must restore this sender's cut text");
        assert!(!hal_has_clipboard_write(&cx), "injected cut wrote to the system clipboard");
    }

    #[test]
    fn host_io_native_widget_paths_do_not_enqueue_external_operations() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.script_data.std.set_grants(HostGrants::NONE);
        let before = cx.platform_ops.len();
        cx.copy_to_clipboard("private");
        cx.set_primary_selection("private");
        cx.open_system_savefile_dialog();
        cx.open_system_openfile_dialog();
        cx.open_system_openfolder_dialog();
        cx.open_system_savefolder_dialog();
        let layer = cx.native_layer_new(crate::native_layer::NativeContent::Web {
            url: "https://example.invalid/private".to_string(),
        });
        cx.native_layer(layer.id()).navigate("https://example.invalid/private", false);
        cx.prepare_audio_playback(LiveId::unique(), VideoSource::Network("https://example.invalid/private".into()), false, false);
        cx.prepare_audio_playback(LiveId::unique(), VideoSource::Filesystem("/etc/passwd".into()), false, false);
        assert_eq!(cx.platform_ops.len(), before);
    }

    /// The primary selection a middle press pastes goes only to the focused input that press
    /// landed on; the paste chord's text goes to the focused input wherever the pointer is.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_middle_press_pastes_the_primary_selection_only_on_the_focused_input() {
        use crate::{area::RectArea, draw_list::{CxRectArea, DrawList}, event::MouseButton, window::WindowHandle};
        use makepad_hal::{input, HalEvent, Id};
        use std::{cell::{Cell, RefCell}, rc::Rc};
        let input_area = Rc::new(Cell::new(Area::Empty));
        let pasted = Rc::new(RefCell::new(Vec::new()));
        let mut cx = Cx::new(Box::new({
            let (input_area, pasted) = (input_area.clone(), pasted.clone());
            move |cx, event| match event {
                // the focused input covers the window's left half
                Event::MouseDown(e) if e.abs.x < 100.0 => {
                    cx.fingers.capture_digit(live_id!(mouse).into(), input_area.get(), Area::Empty, e.time, e.abs)
                }
                Event::TextInput(e) => pasted.borrow_mut().push((e.input.clone(), e.was_paste)),
                _ => {}
            }
        }));
        let list = DrawList::new(&mut cx);
        let draw_list = &mut cx.draw_lists[list.id()];
        draw_list.rect_areas.push(CxRectArea { rect: Rect::default(), draw_clip: Default::default() });
        input_area.set(Area::Rect(RectArea { draw_list_id: list.id(), rect_id: 0, redraw_id: draw_list.redraw_id }));
        cx.set_key_focus(input_area.get());
        cx.keyboard.cycle_key_focus_changed();
        let window = WindowHandle::new(&mut cx);
        let wid = window.window_id();
        cx.windows[wid].is_created = true;
        let window = Id::new(wid.0 as u32, wid.1 as u32);
        let middle = MouseButton::MIDDLE.bits();
        for (x, text) in [(50.0, "on the input"), (150.0, "beside it")] {
            cx.hal_intake(0, HalEvent::MouseDown { window, x, y: 10.0, button: middle, mods: 0 });
            cx.hal_intake(0, HalEvent::MouseUp { window, x, y: 10.0, button: middle, mods: 0 });
            cx.hal_intake(0, HalEvent::Text { window, kind: input::text::PRIMARY_PASTE, text: text.as_bytes(), flags: 0 });
        }
        cx.hal_intake(0, HalEvent::Text { window, kind: input::text::PASTE, text: b"chord", flags: 0 });
        assert_eq!(*pasted.borrow(), [("on the input".to_string(), true), ("chord".to_string(), true)]);
    }
