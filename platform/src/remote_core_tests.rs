    use super::*;

    const GRAB_CHILD: &str = "MAKEPAD_REMOTE_GRAB_TESTS_CHILD";
    /// These tests stand in for the UI thread. Another test's loop exit can clear their grab sinks
    /// if they share a process.
    const IN_OWN_PROCESS: &[&str] = &[
        "a_grab_over_the_pixel_budget_keeps_its_requested_size",
        "a_grabs_pixels_do_not_depend_on_queue_halving",
        "concurrent_65th_grab_waits_for_slot_logs_once_and_completes",
        "encode_grab_png_accepts_frame_over_64_mib_and_matches_pixels",
        "encode_grab_raw_accepts_frame_over_64_mib_and_matches_pixels",
        "encode_grab_rejects_overflowing_scaled_dimensions",
        #[cfg(target_os = "macos")]
        "frames_video_capture_decodes_and_accepts_key_requests",
        #[cfg(target_os = "macos")]
        "frames_video_credit_per_present",
        "run_frames_paces_65_frame_series_through_sliding_window",
        "submit_encode_never_refuses_when_encoder_channel_receives_65_jobs",
    ];

    /// A failed test may leave grab slots held. Stop there so the next test cannot wait for them.
    static GRAB_TEST_FAILED: AtomicBool = AtomicBool::new(false);
    struct MarksAFailure;
    impl Drop for MarksAFailure {
        fn drop(&mut self) {
            if std::thread::panicking() {
                GRAB_TEST_FAILED.store(true, Ordering::SeqCst);
            }
        }
    }

    macro_rules! in_own_process {
        ($name:ident) => {
            if std::env::var_os(GRAB_CHILD).is_none() {
                assert!(IN_OWN_PROCESS.contains(&stringify!($name)),
                    "{} runs in the grab tests' process: list it in IN_OWN_PROCESS", stringify!($name));
                return;
            }
            if GRAB_TEST_FAILED.load(Ordering::SeqCst) {
                println!("{}: not run, a grab test before it failed", stringify!($name));
                return;
            }
            let _marks_a_failure = MarksAFailure;
        };
    }

    #[test]
    fn the_grab_tests_run_in_a_process_of_their_own() {
        if std::env::var_os(GRAB_CHILD).is_some() {
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--test-threads=1"])
            .args(IN_OWN_PROCESS.iter().map(|name| format!("remote::bridge::tests::{name}")))
            .env(GRAB_CHILD, "1")
            .output()
            .unwrap();
        let all = format!("{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        let with = |verdict: &str| -> Vec<&str> {
            IN_OWN_PROCESS.iter().copied()
                .filter(|name| all.contains(&format!("test remote::bridge::tests::{name} ... {verdict}")))
                .collect()
        };
        if let Some(failed) = with("FAILED").first() {
            // libtest prints the panic message below its thread's panic line; the JIT reports it as JSON
            let lines: Vec<&str> = all.lines().collect();
            let mark = format!("thread 'remote::bridge::tests::{failed}' ");
            let panic = lines
                .windows(2)
                .find(|w| w[0].starts_with(&mark) && w[0].contains(" panicked at "))
                .map(|w| format!("{} ({})", w[1].trim(), w[0].trim()))
                .or_else(|| lines.iter().find(|l| l.contains("\"kind\":\"panic\"")).map(|l| l.trim().to_string()))
                .unwrap_or_else(|| "no panic line".to_string());
            panic!("{failed} failed in the grab tests' process: {panic}\n{all}");
        }
        let passed = with("ok");
        assert!(
            passed.len() == IN_OWN_PROCESS.len() && output.status.success(),
            "the grab tests' process ({}) passed {} of the {} listed; not run: {:?}\n{all}",
            output.status,
            passed.len(),
            IN_OWN_PROCESS.len(),
            IN_OWN_PROCESS.iter().filter(|name| !passed.contains(name)).collect::<Vec<_>>()
        );
        println!("the grab tests' process passed {} tests: {}", passed.len(), passed.join(", "));
    }

    // Inject only the execution sample. The real receiver, cancellation and watch stay in the loop.
    struct TestProbe<F>(F);
    impl<F: FnMut() -> ThreadExecSample> ProgressProbe for TestProbe<F> {
        fn sample_thread(&mut self) -> ThreadExecSample { (self.0)() }
        fn sample_jit(&mut self, _quiescent: bool) -> JitWaitSample { JitWaitSample::default() }
    }

    fn wait_config(interval: u64, confirm: u32) -> WatchConfig {
        WatchConfig { probe_interval_ms: interval, stall_confirm_probes: confirm, ..WatchConfig::default() }
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple", all(windows, target_pointer_width = "64")))]
    fn real_busy_ui_thread_outlives_confirm_window_and_applies_click() {
        let progress = UiProgressState::new();
        let _turn = progress.enter_turn();
        let (live, _pending) = CommandLive::new();
        let cfg = wait_config(20, 5);
        let samples = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = channel();
        let (probe_tx, probe_rx) = channel();
        let worker = {
            let (live, samples, stop) = (live.clone(), samples.clone(), stop.clone());
            std::thread::spawn(move || {
                probe_tx.send(UiThreadProbe::for_current_thread()).unwrap();
                // One initial baseline, followed by more than a full confirmation window.
                while samples.load(Ordering::Acquire) <= 1 + cfg.stall_confirm_probes as usize {
                    if stop.load(Ordering::Acquire) { return; }
                    std::hint::spin_loop();
                }
                assert!(live.is_alive(), "the busy UI can still apply the click");
                live.set_stage(CmdStage::Running);
                tx.send(Reply::Ok).unwrap();
            })
        };
        let mut os = probe_rx.recv().unwrap();
        let mut probe = TestProbe(|| {
            let sample = os.sample();
            samples.fetch_add(1, Ordering::Release);
            sample
        });
        let answer = wait_for_reply("click", WaitKind::Turn, &rx, &live, &progress, cfg, &mut probe, None, &|| false, || {});
        stop.store(true, Ordering::Release);
        worker.join().unwrap();
        assert!(matches!(answer, Ok(Reply::Ok)), "click reply after confirmed busy samples: {:?}", answer.err());
        assert!(samples.load(Ordering::Acquire) > 1 + cfg.stall_confirm_probes as usize);
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple", all(windows, target_pointer_width = "64")))]
    fn real_parked_ui_thread_fails_fast_with_blocked_reason() {
        let progress = UiProgressState::new();
        let _turn = progress.enter_turn();
        progress.swap_phase(crate::thread::UiPhase::FrameBuild as u32);
        let (live, pending) = CommandLive::new();
        let cfg = wait_config(20, 5);
        let (tx, rx) = channel::<Reply>();
        let (probe_tx, probe_rx) = channel();
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let worker = {
            let gate = gate.clone();
            std::thread::spawn(move || {
                let mut released = gate.0.lock().unwrap();
                probe_tx.send(UiThreadProbe::for_current_thread()).unwrap();
                while !*released { released = gate.1.wait(released).unwrap(); }
                drop(tx);
            })
        };
        let mut os = probe_rx.recv().unwrap();
        let sleeping = (0..100_000).any(|_| {
            std::thread::yield_now();
            os.sample().state == ThreadExecState::Sleeping
        });
        let probes = std::cell::Cell::new(0u32);
        let mut probe = TestProbe(|| {
            probes.set(probes.get() + 1);
            os.sample()
        });
        // Bound the test by samples even if the OS never reports the expected evidence.
        let answer = if sleeping {
            wait_for_reply("click", WaitKind::Turn, &rx, &live, &progress, cfg, &mut probe, None,
                &|| probes.get() > cfg.stall_confirm_probes + 2, || {})
        } else { Err(WaitError::ClientGone) };
        drop(pending);
        let cancelled_before_release = !live.is_alive();
        *gate.0.lock().unwrap() = true;
        gate.1.notify_one();
        worker.join().unwrap();
        assert!(sleeping, "the target must be observed asleep before starting the wait");
        assert!(matches!(&answer, Err(WaitError::Stalled(s)) if s.contains("blocked or deadlocked")
            && s.contains("phase=frame-build") && s.contains("thread=sleeping")), "unexpected result: {:?}", answer.err());
        assert!(cancelled_before_release);
        assert_eq!(probes.get(), cfg.stall_confirm_probes + 1, "one baseline plus confirmation probes");
    }

    #[test]
    fn dropped_sender_client_gone_or_exited_loop_fails_at_once() {
        use std::cell::Cell;
        let cfg = wait_config(10, 5);
        let count = Cell::new(0);
        let mut probe = TestProbe(|| {
            count.set(count.get() + 1);
            ThreadExecSample { state: ThreadExecState::Sleeping, cpu_ns: Some(0), run_delay_ns: None }
        });
        let (live, pending) = CommandLive::new();
        let progress = UiProgressState::new();
        let (tx, rx) = channel::<()>();
        drop(tx);
        assert_eq!(wait_for_reply("click", WaitKind::Turn, &rx, &live, &progress, cfg, &mut probe, None, &|| false, || {}),
            Err(WaitError::Disconnected));
        assert_eq!(count.get(), 0);

        let (tx, rx) = channel();
        progress.mark_exited();
        assert_eq!(wait_for_reply("click", WaitKind::Turn, &rx, &live, &progress, cfg, &mut probe, None, &|| false, || {}),
            Err(WaitError::Stalled("app event loop exited".into())));
        assert_eq!(count.get(), 0);
        let progress = UiProgressState::new();
        assert_eq!(wait_for_reply("click", WaitKind::Turn, &rx, &live, &progress, cfg, &mut probe, None, &|| true, || {}),
            Err(WaitError::ClientGone));
        drop(pending);
        assert!(!live.is_alive());
        assert!(count.get() <= 1);

        let live = CommandLive::detached();
        live.set_stage(CmdStage::Waiting);
        progress.set_in_pump();
        let polls = Cell::new(0);
        let gone = || {
            polls.set(polls.get() + 1);
            if polls.get() > cfg.stall_confirm_probes { tx.send(()).unwrap(); }
            false
        };
        let before = count.get();
        let answer = wait_for_reply("grab", WaitKind::Grab { not_before_ms: None }, &rx, &live, &progress, cfg,
            &mut probe, Some(&AtomicBool::new(true)), &gone, || panic!("encoder needs no UI wake"));
        assert_eq!(answer, Ok(()));
        assert!(polls.get() > cfg.stall_confirm_probes);
        assert_eq!(count.get(), before, "encoding needs no UI thread probe");
    }

    #[test]
    fn cpu_starved_and_unknown_thread_wait_loop_never_fails() {
        for (state, cpu_ns, delay) in [
            (ThreadExecState::RunningOrRunnable, Some(10_000), true),
            (ThreadExecState::RunningOrRunnable, Some(10_000), false),
            (ThreadExecState::Unknown, Some(10_000), false),
            (ThreadExecState::Unknown, None, false),
        ] {
            let cfg = wait_config(5, 4);
            let progress = UiProgressState::new();
            let _turn = progress.enter_turn();
            let (live, _pending) = CommandLive::new();
            let (tx, rx) = channel();
            let mut samples = 0;
            let mut probe = TestProbe(|| {
                samples += 1;
                if samples == 11 { tx.send(Reply::Ok).unwrap(); }
                ThreadExecSample { state, cpu_ns, run_delay_ns: delay.then_some(samples) }
            });
            let answer = wait_for_reply("click", WaitKind::Turn, &rx, &live, &progress, cfg, &mut probe, None, &|| false, || {});
            assert!(matches!(answer, Ok(Reply::Ok)), "{state:?}, cpu={cpu_ns:?}, run delay={delay}: {:?}", answer.err());
            assert!(live.is_alive(), "a starved or unobservable UI can still apply the command");
            assert_eq!(samples, 11, "one baseline and ten slow probes");
        }
    }

    #[test]
    fn parse_frames_args_accepts_chroma_for_video_only() {
        assert!(parse_frames_args("cap=1 codec=hevc chroma=444").unwrap().full_chroma);
        assert!(!parse_frames_args("cap=1 codec=h264 chroma=420").unwrap().full_chroma);
        assert!(!parse_frames_args("cap=1 codec=hevc").unwrap().full_chroma);
        for args in ["codec=png chroma=444", "codec=png chroma=420", "cap=1 codec=hevc chroma=422"] {
            assert!(parse_frames_args(args).is_err(), "{args}");
        }
    }

    #[test]
    fn frames_video_credit_arguments() {
        let mut args = parse_frames_args("cap=1 codec=h264 credits=2").unwrap();
        assert_eq!(args.credits, Some(2));
        assert_eq!(parse_frames_args("cap=1 codec=h264 credits=0").unwrap().credits, Some(0));
        assert!(parse_frames_args("cap=1 codec=png credits=2").unwrap_err().contains("require a video codec"));
        let mut pending = VecDeque::new();
        let mut video = VideoCapture::new(StreamVideoCodec::H264, args.credits);
        assert!(video.control(&mut args, b"credit=0", &mut pending).is_err());
        let mut args = parse_frames_args("cap=1 codec=h264").unwrap();
        let mut video = VideoCapture::new(StreamVideoCodec::H264, args.credits);
        assert_eq!(video.control(&mut args, b"credit=1", &mut pending).unwrap_err(),
            "frames: credit=N requires credits= at open");
    }

    #[test]
    fn frames_video_credits_keep_the_newest_waiting_picture() {
        let frame = |id| VideoFrame { width: 1, height: 1, rgba: vec![id; 4], time_ns: u64::from(id) };
        let mut credits = Credits::new(None);
        for id in 0..3 {
            assert!(credits.can_spend());
            assert_eq!(credits.offer(frame(id)).unwrap().time_ns, u64::from(id));
        }
        assert!(credits.held.is_none());
        assert_eq!(credits.held_over, 0);

        let mut credits = Credits::new(Some(1));
        assert_eq!(credits.offer(frame(1)).unwrap().time_ns, 1);
        assert!(!credits.can_spend());
        assert!(credits.offer(frame(2)).is_none());
        assert_eq!(credits.held_over, 0);
        assert!(credits.offer(frame(3)).is_none());
        assert_eq!(credits.held_over, 1);
        assert_eq!(credits.grant(1).unwrap().time_ns, 3);
        assert!(!credits.can_spend());
        assert!(credits.grant(1).is_none());
        assert_eq!(credits.left, Some(1));
        assert_eq!(credits.offer(frame(4)).unwrap().time_ns, 4);
        assert_eq!(credits.left, Some(0));
        assert!(credits.grant(u32::MAX).is_none());
        assert!(credits.grant(1).is_none());
        assert_eq!(credits.left, Some(u32::MAX));
    }

    #[test]
    fn scale_rgba_area_preserves_thin_lines_and_flat_fields() {
        let mut src = vec![255; 500 * 500 * 4];
        // Point sampling at 5:3 skips source column/row 2 in each period.
        for (i, pixel) in src.chunks_exact_mut(4).enumerate() {
            if i % 500 % 5 == 2 || i / 500 % 5 == 2 {
                pixel[..3].fill(0);
            }
        }
        let mut dst = vec![0; 300 * 300 * 4];
        let mut scratch = ScaleScratch::default();
        scale_rgba_area(&src, 500, 500, &mut dst, 300, 300, &mut scratch);
        // Sample away from crossings. Each stroke covers 3/5 of its destination pixel.
        assert_eq!(dst[0], 255);
        for p in (1..300).step_by(3) {
            assert_eq!(dst[p * 4], 102, "column {p}");
            assert_eq!(dst[p * 300 * 4], 102, "row {p}");
        }
        let flat = [17, 42, 200, 255];
        for pixel in src.chunks_exact_mut(4) { pixel.copy_from_slice(&flat); }
        scale_rgba_area(&src, 500, 500, &mut dst, 300, 300, &mut scratch);
        assert!(dst.chunks_exact(4).all(|p| p == flat));
        scale_rgba_area(&dst[..3 * 2 * 4], 3, 2, &mut src[..7 * 5 * 4], 7, 5, &mut scratch);
        assert!(src[..7 * 5 * 4].chunks_exact(4).all(|p| p == flat));

        // Box-filter vertically and interpolate horizontally, including the two clamped ends.
        let mixed = [[0; 4], [80; 4], [40; 4], [120; 4]].concat();
        scale_rgba_area(&mixed, 2, 2, &mut dst[..16], 4, 1, &mut scratch);
        assert_eq!(&dst[..16], &[[20; 4], [40; 4], [80; 4], [100; 4]].concat());
    }

    fn exact_area_pixel(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32, dx: u32, dy: u32) -> [u8; 4] {
        let (sw, sh, dw, dh) = (u128::from(sw), u128::from(sh), u128::from(dw), u128::from(dh));
        let (x0, y0) = (u128::from(dx) * sw, u128::from(dy) * sh);
        let (x1, y1) = (x0 + sw, y0 + sh);
        let mut sum = [0u128; 4];
        for y in y0/dh..y1.div_ceil(dh) {
            let cy = ((y + 1) * dh).min(y1) - (y * dh).max(y0);
            for x in x0/dw..x1.div_ceil(dw) {
                let cx = ((x + 1) * dw).min(x1) - (x * dw).max(x0);
                let i = ((y * sw + x) * 4) as usize;
                for c in 0..4 { sum[c] += u128::from(src[i+c]) * cx * cy; }
            }
        }
        let area = sw * sh;
        sum.map(|v| ((v + area/2) / area) as u8)
    }

    #[test]
    fn scale_rgba_area_fractional_boxes_match_rational_coverage() {
        let mut src = vec![255; 320 * 200 * 4];
        for (i, p) in src.chunks_exact_mut(4).enumerate() {
            let (x, y) = (i % 320, i / 320);
            if x == 48 { p[0] = 0; }
            if y == 91 { p[1] = 0; }
            p[2] = (x ^ y) as u8;
            p[3] = (x * 37 + y * 73) as u8;
        }
        let mut dst = vec![0; 86 * 54 * 4];
        let mut scratch = ScaleScratch::default();
        scale_rgba_area(&src, 320, 200, &mut dst, 86, 54, &mut scratch);
        for (i, p) in dst.chunks_exact(4).enumerate() {
            let (x, y) = ((i % 86) as u32, (i / 86) as u32);
            let exact = exact_area_pixel(&src, 320, 200, 86, 54, x, y);
            for c in 0..4 {
                assert!(p[c].abs_diff(exact[c]) <= 1, "({x},{y}) channel {c}: {} vs {}", p[c], exact[c]);
            }
            if x * 320 < 49 * 86 && (x + 1) * 320 > 48 * 86 { assert!(p[0] < 255, "column {x}"); }
            if y * 200 < 92 * 54 && (y + 1) * 200 > 91 * 54 { assert!(p[1] < 255, "row {y}"); }
        }
        let flat = [17, 42, 200, 255];
        for p in src.chunks_exact_mut(4) { p.copy_from_slice(&flat); }
        scale_rgba_area(&src, 320, 200, &mut dst, 86, 54, &mut scratch);
        assert!(dst.chunks_exact(4).all(|p| p == flat));
    }

    #[test]
    fn scale_rgba_area_two_by_two_matches_separable() {
        let mut src: Vec<u8> = (0..8*6*4).map(|i| (i * 73 + i / 7) as u8).collect();
        let flat = [13, 23, 179, 251];
        let mut fast = [0; 4*3*4];
        let mut separable = [0; 4*3*4];
        let mut scratch = ScaleScratch::default();
        for flat_field in [false, true] {
            if flat_field {
                for p in src.chunks_exact_mut(4) { p.copy_from_slice(&flat); }
            }
            scale_rgba_area(&src, 8, 6, &mut fast, 4, 3, &mut scratch);
            scale_rgba_area_separable(&src, 8, 6, &mut separable, 4, 3, &mut scratch);
            assert_eq!(fast, separable);
            for (i, p) in fast.chunks_exact(4).enumerate() {
                assert_eq!(p, exact_area_pixel(&src, 8, 6, 4, 3, (i % 4) as u32, (i / 4) as u32));
                if flat_field { assert_eq!(p, flat); }
            }
        }
    }

    #[test]
    fn scale_rgba_area_extreme_ratios_and_visibility_boundaries() {
        let flat = [17, 42, 200, 255];
        let mut src = flat.repeat(512 * 512);
        let mut scratch = ScaleScratch::default();
        let mut dst = [0; 4];
        scale_rgba_area(&src, 512, 512, &mut dst, 1, 1, &mut scratch);
        assert_eq!(dst, flat);
        src.fill(255);
        // Two dark interior rows/columns are visible at 1/512. A single
        // black row rounds to white vertically from ratio 507 due to 8.7 rounding.
        for (i, p) in src.chunks_exact_mut(4).enumerate() {
            if matches!(i / 512, 93 | 318) { p[0] = 0; }
            if matches!(i % 512, 93 | 318) { p[1] = 0; }
        }
        scale_rgba_area(&src, 512, 512, &mut dst, 1, 1, &mut scratch);
        assert_eq!(dst, [254, 254, 255, 255]);
        let mut line = vec![255; 506 * 4];
        line[252*4..253*4].fill(0);
        for (sw, sh) in [(1, 506), (506, 1)] {
            scale_rgba_area(&line, sw, sh, &mut dst, 1, 1, &mut scratch);
            assert_eq!(dst, [254; 4], "interior stroke in {sw}x{sh}");
        }
        let mut split = [0; 8];
        scale_rgba_area(&line[..505*4], 1, 505, &mut split, 1, 2, &mut scratch);
        assert_eq!(split, [254; 8], "each output pixel contains half the stroke");
    }

    #[test]
    fn scale_rgba_area_reuses_scratch_across_sizes_and_identity_axes() {
        let mut scratch = ScaleScratch::default();
        for (sw, sh, dw, dh) in [(21, 8, 13, 7), (5, 3, 3, 2), (3, 3, 7, 3), (7, 5, 7, 2), (5, 7, 2, 7)] {
            let src: Vec<u8> = (0..sw*sh*4).map(|i| (i * 19 + 21) as u8).collect();
            let mut reused = vec![0; (dw*dh*4) as usize];
            let mut fresh = reused.clone();
            scale_rgba_area(&src, sw, sh, &mut reused, dw, dh, &mut scratch);
            scale_rgba_area(&src, sw, sh, &mut fresh, dw, dh, &mut ScaleScratch::default());
            assert_eq!(reused, fresh);
            assert_eq!(&scratch.vrow[sw as usize*4..], &[0; 4]);
            if dw <= sw && dh <= sh {
                for (i, p) in reused.chunks_exact(4).enumerate() {
                    let exact = exact_area_pixel(&src, sw, sh, dw, dh, i as u32 % dw, i as u32 / dw);
                    assert!(p.iter().zip(exact).all(|(v, e)| v.abs_diff(e) <= 1));
                }
            }
            let flat = [37, 71, 192, 249];
            scale_rgba_area(&flat.repeat((sw*sh) as usize), sw, sh, &mut reused, dw, dh, &mut scratch);
            assert!(reused.chunks_exact(4).all(|p| p == flat));
        }
        let ramp = [[0; 4], [80; 4]].concat();
        let exact = [[0; 4], [20; 4], [60; 4], [80; 4]].concat();
        for (sw, sh, dw, dh) in [(2, 1, 4, 1), (1, 2, 1, 4)] {
            let mut out = [0; 16];
            scale_rgba_area(&ramp, sw, sh, &mut out, dw, dh, &mut scratch);
            assert!(out.iter().zip(&exact).all(|(v, &e)| v.abs_diff(e) <= 1));
        }
    }

    #[test]
    fn scale_rgba_area_simd_matches_scalar() {
        let mut scalar_scratch = ScaleScratch::default();
        let mut simd_scratch = ScaleScratch::default();
        for (sw, sh, dw, dh) in [
            (320, 200, 192, 120), (129, 97, 77, 59),
            (320, 200, 86, 54), (321, 201, 85, 53),
            (30, 20, 15, 10), (30, 20, 70, 50),
            (43_691, 1, 21_845, 1), (130, 2, 2, 2),
        ] {
            let src: Vec<u8> = (0..sw * sh * 4).map(|i| ((i * 73) ^ (i >> 3) ^ (i >> 11)) as u8).collect();
            let mut scalar = vec![0; (dw * dh * 4) as usize];
            let mut simd = vec![0; scalar.len()];
            scale_rgba_area_separable_mode(&src, sw, sh, &mut scalar, dw, dh, &mut scalar_scratch, false);
            scale_rgba_area_separable_mode(&src, sw, sh, &mut simd, dw, dh, &mut simd_scratch, true);
            assert_eq!(simd, scalar, "{sw}x{sh} -> {dw}x{dh}");
            if sw == 43_691 {
                let HorizontalPlan::BoxSpan { spans, .. } = &simd_scratch.h_plan else { panic!("expected box spans") };
                assert!(spans.iter().any(|s| s.wf > i16::MAX as u32), "exercise unsigned edge weights");
            }
            if sw == dw * 2 && sh == dh * 2 {
                simd.fill(0);
                scale_rgba_area(&src, sw, sh, &mut simd, dw, dh, &mut simd_scratch);
                assert_eq!(simd, scalar, "2x2 fast path");
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn frames_video_peers() -> (makepad_remote::Conn, makepad_remote::Conn, Receiver<Cmd>) {
        use makepad_remote::{carrier::Carrier, frame::FrameReader, Endpoint};
        use std::os::unix::net::UnixStream;

        fn carrier(stream: UnixStream) -> Carrier {
            Carrier {
                reader: FrameReader::new(Box::new(stream.try_clone().unwrap())),
                writer: Box::new(stream.try_clone().unwrap()),
                shutdown: Box::new(move || { let _ = stream.shutdown(std::net::Shutdown::Both); }),
            }
        }
        let ep = Endpoint::new("capture-test");
        let (ui, cmds) = LocalGrabQueue::channel();
        ep.register("frames", 1, frames_service_with(ui));
        let (a, b) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            let car = carrier(a);
            ep.serve_peer(car.reader, car.writer, car.shutdown, "", 0).unwrap()
        });
        let client = Endpoint::new("capture-client").connect(carrier(b), "test").unwrap();
        (client, server.join().unwrap(), cmds)
    }

    // Answer the same grab command that forces an idle window to present.
    #[cfg(target_os = "macos")]
    fn serve_forced_present(cmds: &Receiver<Cmd>, window: usize, width: u32, height: u32, data: Vec<u8>) {
        let cmd = cmds.recv_timeout(Duration::from_secs(30)).expect("the service requests a forced present");
        let Cmd::Grab { window: requested_window, grabs, tx, .. } = cmd else {
            panic!("expected a grab for the forced present");
        };
        assert_eq!(requested_window, Some(window));
        let sink = grab_sinks().lock().unwrap().remove(&grabs[0].0).unwrap();
        assert!(sink.raw_output);
        assert!(tx.send(Reply::Ok).is_ok());
        assert!(sink.tx.send(Ok(Grabbed { window_id: window, width, height, data,
            capture_ms: 0., encode_ms: 0., backend_png: false, drawn: None, _bytes: None })).is_ok());
    }

    #[cfg(target_os = "macos")]
    fn next_video_record(ch: &makepad_remote::Channel) -> makepad_remote::frames::Record {
        match ch.recv_timeout(Duration::from_secs(30)) {
            Ok(makepad_remote::Event::Data(msg)) => makepad_remote::frames::decode_record(&msg).unwrap(),
            event => panic!("expected an encoded unit, got {event:?}"),
        }
    }

    /// Feed the capture-delivery boundary and exercise the service, channel and real codecs.
    /// VideoToolbox can run this without a window server or a HAL test session.
    #[cfg(target_os = "macos")]
    #[test]
    fn frames_video_capture_decodes_and_accepts_key_requests() {
        in_own_process!(frames_video_capture_decodes_and_accepts_key_requests);
        use makepad_remote::frames;

        let _lock = grab_test_lock();
        let (client, server, cmds) = frames_video_peers();
        let window = 8673;
        let request = frames::Request { window: Some(window), cap: true, codec: Some("h264"), scale: Some(0.5), ..Default::default() };
        let ch = client.open("frames", &request.video_args(2000, None)).unwrap();
        let rgba = vec![128; 323 * 243 * 4];
        serve_forced_present(&cmds, window, 323, 243, rgba.clone());
        let first = next_video_record(&ch);
        assert_eq!(first.flag("key"), Some(true), "the stream must start independently decodable");
        assert_eq!(first.text("codec").as_deref(), Some("h264"));
        assert_eq!(first.flag("full_chroma"), Some(VideoStreamEncoder::caps().full_chroma));
        assert!(first.json.contains(r#""codecs":["h264""#));
        let mut decoder = makepad_video::VideoStreamDecoder::new(StreamVideoCodec::H264).unwrap();
        let mut decoded = decoder.push_packet(&first.bytes, first.num("pts").unwrap() as i64).unwrap();
        decoded.extend(decoder.flush().unwrap());
        assert_eq!(decoded.iter().map(|f| (f.width, f.height)).collect::<Vec<_>>(), [(162, 122)]);
        crate::screen_capture::deliver_capture_frame(Some(window), 323, 243, &rgba);
        let delta = next_video_record(&ch);
        assert_eq!(delta.flag("key"), Some(false), "the second unit should be predicted");
        ch.send(b"kbps=1000".to_vec()).unwrap();
        ch.send(b"fps=60".to_vec()).unwrap();
        ch.send(b"key".to_vec()).unwrap();
        serve_forced_present(&cmds, window, 323, 243, rgba);
        let key = next_video_record(&ch);
        assert_eq!(key.flag("key"), Some(true), "an idle window answers key without an app update");
        assert!(key.num("pts").unwrap() > delta.num("pts").unwrap());
        ch.close(makepad_remote::conn::CLOSE_NORMAL, "");
        client.close("test finished");
        server.close("test finished");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn frames_video_credit_per_present() {
        in_own_process!(frames_video_credit_per_present);
        let _lock = grab_test_lock();
        let (client, server, cmds) = frames_video_peers();
        let window = 8674;
        let fps = 60.0;
        let request = makepad_remote::frames::Request { window: Some(window), codec: Some("h264"),
            cap: true, credits: Some(1), fps: Some(fps), ..Default::default() };
        let ch = client.open("frames", &request.video_args(2000, None)).unwrap();
        let rgba = |gray| [gray, gray, gray, 255].repeat(64 * 64);
        let mut decoder = makepad_video::VideoStreamDecoder::new(StreamVideoCodec::H264).unwrap();
        let mut check_gray = |record: &makepad_remote::frames::Record, gray| {
            let pts = record.num("pts").unwrap() as i64;
            let mut pictures = decoder.push_packet(&record.bytes, pts).unwrap();
            pictures.extend(decoder.flush().unwrap());
            assert_eq!(pictures.len(), 1, "one decoded picture per record");
            let picture = &pictures[0];
            assert_eq!((picture.width, picture.height), (64, 64));
            let rgb = picture.to_rgb8();
            assert!(rgb.iter().all(|v| v.abs_diff(gray) <= 4), "expected gray {gray}, got {:?}", &rgb[..3]);
        };
        serve_forced_present(&cmds, window, 64, 64, rgba(128));
        let first = next_video_record(&ch);
        assert_eq!(first.flag("key"), Some(true));
        check_gray(&first, 128);
        for gray in [48, 208] {
            // Space the presents by the subscribed capture interval so both reach the sink.
            std::thread::sleep(Duration::from_secs_f64(1.0 / fps));
            crate::screen_capture::deliver_capture_frame(Some(window), 64, 64, &rgba(gray));
            ch.send(b"credit=1".to_vec()).unwrap();
            check_gray(&next_video_record(&ch), gray);
        }
        ch.close(makepad_remote::conn::CLOSE_NORMAL, "");
        client.close("test finished");
        server.close("test finished");
    }

    #[test]
    fn dblclick_is_one_input_batch() {
        use MouseKind::{Down, Move, Up};

        let params = Params(vec![
            ("k".into(), "dblclick".into()),
            ("x".into(), "50".into()),
            ("y".into(), "60".into()),
        ]);
        let mut fingers = crate::event::CxFingers::default();
        let mut kinds = Vec::new();
        let mut taps = Vec::new();
        for input in mouse_inputs(&params, None).unwrap() {
            let Input::Mouse { kind, x, y, time, .. } = input else { panic!("expected mouse input") };
            assert_eq!((x, y, time), (50.0, 60.0, None), "all events use the point and the batch clock");
            kinds.push(kind);
            if kind == Down {
                taps.push(fingers.process_tap_count(crate::makepad_math::dvec2(x, y), 10.0));
            }
        }
        assert!(matches!(kinds.as_slice(), [Move, Down, Up, Down, Up]), "expected two clicks in one batch");
        assert_eq!(taps, [1, 2]);
    }

    #[test]
    fn scroll_phase_names() {
        assert_eq!(pad_scroll_phase("changed"), Some(ScrollPhase::Changed));
        assert_eq!(pad_scroll_phase("momentum"), Some(ScrollPhase::Momentum));
        assert_eq!(pad_scroll_phase("momentum_ended"), Some(ScrollPhase::MomentumEnded));
        assert_eq!(pad_scroll_phase("wobble"), None);
    }

    #[test]
    fn file_drop_requires_unambiguous_path_coordinates_and_options() {
        let path = std::env::temp_dir()
            .join("reference car.png")
            .to_string_lossy()
            .into_owned();
        let fields = vec![
            ("path".into(), path.clone()),
            ("x".into(), "12.5".into()),
            ("y".into(), "20".into()),
        ];
        let mut valid = fields.clone();
        valid.extend([("w".into(), "2".into()), ("wait".into(), "1".into())]);
        assert!(
            matches!(parse_file_input(&Params(valid), FileInput::Drop), Ok((Some(2), Input::DropFile { path: p, x: 12.5, y: 20.0 }, true)) if p == path)
        );
        for (key, value) in [
            ("path", "relative.png"),
            ("path", ""),
            ("path", "/tmp/invalid\0.png"),
            ("x", "NaN"),
            ("x", "inf"),
            ("x", "-1"),
            ("y", ""),
            ("w", "two"),
            ("w", "-1"),
            ("wait", "sometimes"),
            ("paths", "ignored.png"),
        ] {
            let mut invalid = fields.clone();
            invalid.retain(|(name, _)| name != key);
            invalid.push((key.into(), value.into()));
            assert!(
                parse_file_input(&Params(invalid), FileInput::Drop).is_err(),
                "{key} accepted invalid value"
            );
        }
        let mut duplicate = fields.clone();
        duplicate.push(("path".into(), path.clone()));
        assert!(parse_file_input(&Params(duplicate), FileInput::Drop).is_err());
        let mut aliases = fields.clone();
        aliases.extend([("w".into(), "1".into()), ("window".into(), "2".into())]);
        assert!(parse_file_input(&Params(aliases), FileInput::Drop).is_err());
        let mut long_path = fields.clone();
        long_path[0].1 = format!("{path}{}", "a".repeat(4096));
        assert!(parse_file_input(&Params(long_path), FileInput::Drop).is_err());
        // a drag takes what a drop takes; its end only the window and the wait
        assert!(
            matches!(parse_file_input(&Params(fields.clone()), FileInput::Drag), Ok((None, Input::DragFile { path: p, x: 12.5, y: 20.0 }, false)) if p == path)
        );
        assert!(parse_file_input(&Params(Vec::new()), FileInput::Drag).is_err_and(|e| e.contains("drag requires path=")));
        assert!(matches!(parse_file_input(&Params(vec![("w".into(), "1".into())]), FileInput::DragEnd), Ok((Some(1), Input::DragFileEnd, false))));
        assert!(parse_file_input(&Params(fields), FileInput::DragEnd).is_err_and(|e| e.contains("unknown drag_end parameter")));
    }

    #[test]
    fn remote_core_key_down_can_forward_text_separately() {
        let mut p = Params(vec![("k".into(), "down".into()), ("c".into(), "KeyA".into())]);
        assert!(matches!(key_inputs(&p).unwrap().as_slice(),
            [Input::Key { down: true, code: KeyCode::KeyA, .. }, Input::Text(text)] if text == "a"));
        p.0.push(("no_text".into(), "1".into()));
        assert!(matches!(key_inputs(&p).unwrap().as_slice(),
            [Input::Key { down: true, code: KeyCode::KeyA, .. }]));
    }

    #[test]
    fn key_codes_accept_short_and_long_names() {
        assert_eq!(KeyCode::from_name("a"), Some(KeyCode::KeyA));
        assert_eq!(KeyCode::from_name("KeyA"), Some(KeyCode::KeyA));
        assert_eq!(KeyCode::from_name("enter"), Some(KeyCode::ReturnKey));
        assert_eq!(KeyCode::from_name("ArrowLeft"), Some(KeyCode::ArrowLeft));
        assert_eq!(KeyCode::from_name("nope"), None);
    }

    #[test]
    fn numbers_stay_compact_and_strings_escape() {
        assert_eq!(num(1680.0), "1680");
        assert_eq!(num(2.0), "2");
        assert_eq!(num(1.5), "1.5");
        assert_eq!(json_str("a\"b\n"), "\"a\\\"b\\n\"");
    }

    fn words(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_string).collect()
    }

    /// Every route of the HTTP bridge is a command of the endpoint, by its route name.
    #[test]
    fn every_former_route_resolves_to_a_command() {
        let routes = [
            ("status", 1),
            ("gamepads", 1),
            ("activity", 1),
            ("worker_violations", 1),
            ("confine", 1),
            ("mouse", 1),
            ("click", 1),
            ("move", 1),
            ("key", 1),
            ("text", 1),
            ("drop", 1),
            ("drag", 1),
            ("drag_end", 1),
            ("trace", 1),
            ("step", 1),
            ("settled", 1),
            ("uicounts", 1),
            ("cap pause", 2),
            ("cap resume", 2),
            ("cap start", 2),
            ("cap stop", 2),
            ("input record", 2),
            ("input replay", 2),
            ("input stop", 2),
            ("input status", 2),
            ("front", 1),
            ("close", 1),
            ("resize", 1),
            ("window", 1),
            ("ai", 1),
            ("ai transcript", 2),
            ("handsoff", 1),
            ("tweak", 1),
            ("tweak state", 2),
            ("tweak apply", 2),
            ("tweak diff", 2),
            ("tweak clear", 2),
            ("tweak final", 2),
            ("tweak op", 2),
            ("shader consts", 2),
            ("shader const", 2),
            ("gpu_inventory", 1),
            ("quit", 1),
            ("log", 1),
            ("cpu", 1),
            ("net", 1),
            ("loop", 1),
            ("midi", 1),
            ("cursor", 1),
        ];
        for (line, used) in routes {
            let r = resolve(&words(line)).unwrap_or_else(|e| panic!("{line}: {e}"));
            assert_eq!((r.key, r.used), (line, used), "{line}");
        }
        for &(op, _) in makepad_remote::params::DESIGN {
            let design = resolve(&words(&format!("design {op}"))).unwrap();
            assert_eq!((design.key, design.sub.as_deref(), design.used), ("design", Some(op), 2));
        }
        assert!(design_reads("tree", &[]) && design_reads("pick", &[]) && design_reads("props", &[]) && design_reads("locate", &[]));
        assert!(design_reads("verify", &[]), "verification stays available during user activity");
        assert!(!design_reads("apply", &[]) && !design_reads("pose", &[]));
        for op in ["drop", "preview_chunk"] {
            assert!(design_reads(op, &[]), "{op} must answer without waiting for a frame");
        }
        for op in ["preview", "revert"] {
            assert!(!design_reads(op, &[]), "{op} must use the guarded mutation route");
        }
        assert!(design_reads("theme", &[("get".into(), "1".into())]));
        assert!(!design_reads("theme", &[("set".into(), "1".into())]));
        assert!(resolve(&words("design")).is_err());
        for removed in ["snap", "dump", "focus"] {
            assert!(resolve(&words(removed)).unwrap_err().contains("unknown command"));
        }
        assert!(resolve(&words("nope")).unwrap_err().contains("unknown command"));
        let unknown = resolve(&words("m")).unwrap_err();
        assert!(unknown.starts_with("unknown command `m`: the commands are "), "{unknown}");
        assert!(unknown.contains("mouse, click, move"), "{unknown}");
        assert_eq!(unknown.matches("cap").count(), 1, "{unknown}");
        assert!(unknown.ends_with("(`help` describes each)"), "{unknown}");
        // the table has no command the test above does not know of
        // design, and the four client-side ones
        assert_eq!(COMMANDS.len(), routes.len() + 1 + CLIENT_SIDE.len(), "COMMANDS and the route list disagree");
    }

    #[test]
    fn grabs_are_client_side_and_say_where() {
        for line in ["grab", "gseq n=2", "gq", "tweak grab"] {
            let msg = resolve(&words(line)).unwrap_err();
            assert!(msg.contains("client-side") && msg.contains("frames"), "{line}: {msg}");
        }
        for name in CLIENT_SIDE {
            assert!(COMMANDS.iter().any(|c| c.words == *name), "{name} is documented in help");
        }
    }

    /// Tests that touch the process's grab state (`PENDING_GRABS`, `GRAB_BYTES`, the grab
    /// window) take this, so one test's slots or pixels never land in another's.
    static GRAB_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn grab_test_lock() -> std::sync::MutexGuard<'static, ()> {
        GRAB_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[derive(Clone)]
    struct LocalGrabQueue(Arc<Mutex<Sender<Cmd>>>);

    impl LocalGrabQueue {
        fn channel() -> (Self, Receiver<Cmd>) {
            let (tx, rx) = channel();
            (Self(Arc::new(Mutex::new(tx))), rx)
        }
    }

    impl GrabSubmit for LocalGrabQueue {
        fn ask_grab(&self, make: impl FnOnce(Sender<Reply>) -> Cmd) -> Reply {
            let (tx, rx) = channel();
            if self.0.lock().unwrap().send(make(tx)).is_err() {
                return Reply::Err("local grab queue closed".into());
            }
            rx.recv_timeout(Duration::from_secs(60))
                .unwrap_or_else(|e| Reply::Err(format!("local grab queue: {e}")))
        }

        fn receive_grab(&self, rx: &Receiver<Result<Grabbed, String>>, _: Instant,
            _: &AtomicBool, _: &dyn Fn() -> bool) -> Result<Grabbed, String>
        {
            rx.recv_timeout(Duration::from_secs(60)).map_err(|e| e.to_string())?
        }

        fn cancel_grabs(&self, ids: Vec<u64>) {
            let _ = self.0.lock().unwrap().send(Cmd::CancelGrabs(ids));
        }
    }

    /// Waits (up to 2 s) for every grab slot to be released: the encoder worker drops a job's
    /// sink, and its permit, just after it delivered the grab.
    fn wait_for_no_pending_grabs() -> bool {
        let until = Instant::now() + Duration::from_secs(2);
        while PENDING_GRABS.load(Ordering::SeqCst) != 0 {
            if Instant::now() >= until {
                return false;
            }
            std::thread::yield_now();
        }
        true
    }

    /// A slot past the window, for a burst that bypasses it (as a direct encoder submit does).
    fn burst_permit() -> GrabPermit {
        PENDING_GRABS.fetch_add(1, Ordering::SeqCst);
        GrabPermit(())
    }

    /// A 2x2 RGBA readback for `sink`.
    fn tiny_grab_job(sink: GrabSink) -> EncodeJob {
        EncodeJob {
            sink,
            width: 2,
            height: 2,
            pixels: crate::HostBuf::from_vec(vec![200; 16]),
            stride: 8,
            order: GrabOrder::Rgba,
            origin: GrabOrigin::TopLeft,
            capture_ms: 0.0,
            backend_png: false,
            bytes: None,
        }
    }

    fn grab_test_job(width: u32, height: u32, pixels: Vec<u8>) -> EncodeJob {
        let (tx, _) = sync_channel(1);
        EncodeJob {
            sink: GrabSink {
                encoding: Arc::new(AtomicBool::new(false)),
                id: GRAB_ID_BASE + NEXT_ID.fetch_add(1, Ordering::Relaxed),
                window: None,
                requested_at: Instant::now(),
                scale: 1.0,
                raw_output: false,
                cancelled: Arc::new(AtomicBool::new(false)),
                tx,
                // GrabSink releases its slot on drop, including for direct encoder calls.
                _permit: try_acquire_grab_slot().expect("a free grab slot"),
            },
            width,
            height,
            pixels: crate::HostBuf::from_vec(pixels),
            stride: width as usize * 4,
            order: GrabOrder::Rgba,
            origin: GrabOrigin::TopLeft,
            capture_ms: 0.0,
            backend_png: false,
            bytes: None,
        }
    }

    const GRAB_MARKERS: [(usize, usize, [u8; 4]); 3] = [
        (0, 0, [13, 29, 47, 91]),
        (2048, 2048, [53, 71, 97, 127]),
        (4095, 4096, [83, 107, 151, 211]),
    ];

    fn grab_one_row_over_64_mib() -> EncodeJob {
        let (width, height) = (4096, 4097);
        let template = [7, 41, 89, 255].repeat(width);
        let mut pixels = vec![0; template.len() * height];
        for row in pixels.chunks_exact_mut(template.len()) {
            row.copy_from_slice(&template);
        }
        for (x, y, marker) in GRAB_MARKERS {
            let i = (y * width + x) * 4;
            pixels[i..i + 4].copy_from_slice(&marker);
        }
        grab_test_job(width as u32, height as u32, pixels)
    }

    #[test]
    fn encode_grab_png_accepts_frame_over_64_mib_and_matches_pixels() {
        in_own_process!(encode_grab_png_accepts_frame_over_64_mib_and_matches_pixels);
        use makepad_zune_png::{makepad_zune_core::bytestream::ZCursor, PngDecoder};

        let _lock = grab_test_lock();
        let mut job = grab_one_row_over_64_mib();
        job.order = GrabOrder::Bgra;
        job.origin = GrabOrigin::BottomLeft;
        let (w, h, png) = encode_grab(&job).unwrap();
        drop(job);
        assert_eq!((w, h), (4096, 4097));
        let mut decoder = PngDecoder::new(ZCursor::new(&png));
        let rgba = decoder.decode_raw().unwrap();
        assert_eq!(decoder.dimensions(), Some((4096, 4097)));
        assert_eq!(decoder.colorspace(), Some(ColorSpace::RGBA));
        assert_eq!(rgba.len(), 4096 * 4097 * 4);
        for (x, y, [b, g, r, a]) in GRAB_MARKERS {
            let decoded_y = 4096 - y;
            let i = (decoded_y * 4096 + x) * 4;
            assert_eq!(&rgba[i..i + 4], &[r, g, b, a], "PNG pixel ({x}, {decoded_y})");
        }
    }

    #[test]
    fn encode_grab_raw_accepts_frame_over_64_mib_and_matches_pixels() {
        in_own_process!(encode_grab_raw_accepts_frame_over_64_mib_and_matches_pixels);
        let _lock = grab_test_lock();
        let mut job = grab_one_row_over_64_mib();
        job.sink.raw_output = true;
        let (w, h, raw) = encode_grab(&job).unwrap();
        assert_eq!((w, h), (4096, 4097));
        assert_eq!(raw.len(), 4096 * 4097 * 4);
        for (x, y, marker) in GRAB_MARKERS {
            let i = (y * 4096 + x) * 4;
            assert_eq!(&raw[i..i + 4], &marker, "raw pixel ({x}, {y})");
        }
    }

    #[test]
    fn row_halver_matches_iterated_halve_pixels_bit_for_bit() {
        let (width, height) = (67, 35);
        let stride = width * 4 + 12;
        let mut seed = 42u32;
        let pixels: Vec<u8> = (0..stride * height).map(|_| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 24) as u8
        }).collect();

        let mut expected = halve_pixels(&pixels, width, height, stride).unwrap();
        for halvings in 1..=3 {
            let w = width >> halvings;
            let h = height >> halvings;
            let mut halver = RowHalver::new(width, halvings);
            for y in 0..h {
                assert_eq!(
                    halver.row(&pixels, stride, y),
                    &expected[y * w * 4..(y + 1) * w * 4],
                    "memory row {y} after {halvings} halvings"
                );
            }
            if halvings < 3 {
                expected = halve_pixels(&expected, w, h, w * 4).unwrap();
            }
        }
    }

    #[test]
    fn encode_grab_rejects_overflowing_scaled_dimensions() {
        in_own_process!(encode_grab_rejects_overflowing_scaled_dimensions);
        let _lock = grab_test_lock();
        let mut job = grab_test_job(2, 2, vec![0; 16]);
        job.sink.scale = 1e12;
        for raw_output in [false, true] {
            job.sink.raw_output = raw_output;
            assert_eq!(
                encode_grab(&job).unwrap_err(),
                "scaled grab dimension exceeds PNG/u32 range",
                "raw_output={raw_output}"
            );
        }
    }

    /// A gseq of a 4K window outran the encoder and its frames came back halved again and again
    /// (1920x1080 down to 7x4): over the pixel budget a frame is halved only while its requested
    /// size allows, then it queues as it is.
    #[test]
    fn a_grab_over_the_pixel_budget_keeps_its_requested_size() {
        in_own_process!(a_grab_over_the_pixel_budget_keeps_its_requested_size);
        let _lock = grab_test_lock();
        start_encoder().unwrap();
        // other grabs' pixels fill the budget
        GRAB_BYTES.fetch_add(GRAB_QUEUE_BUDGET_BYTES, Ordering::Relaxed);
        let mut sizes = Vec::new();
        for (i, scale) in [0.5, 1.0].into_iter().enumerate() {
            let (tx, rx) = sync_channel(1);
            let sink = GrabSink {
                encoding: Arc::new(AtomicBool::new(false)),
                id: GRAB_ID_BASE + (1 << 40) + i as u64,
                window: None,
                requested_at: Instant::now(),
                scale,
                raw_output: true,
                cancelled: Arc::new(AtomicBool::new(false)),
                tx,
                _permit: try_acquire_grab_slot().expect("a free grab slot"),
            };
            let pixels = crate::HostBuf::from_vec(vec![128u8; 64 * 32 * 4]);
            submit_encode(
                EncodeJob {
                    sink,
                    width: 64,
                    height: 32,
                    pixels,
                    stride: 64 * 4,
                    order: GrabOrder::Rgba,
                    origin: GrabOrigin::TopLeft,
                    capture_ms: 0.0,
                    backend_png: false,
                    bytes: None,
                },
                true,
            );
            let grabbed = rx.recv_timeout(Duration::from_secs(10)).expect("the grab is answered");
            sizes.push(grabbed.map(|g| (g.width, g.height)));
        }
        GRAB_BYTES.fetch_sub(GRAB_QUEUE_BUDGET_BYTES, Ordering::Relaxed);
        assert_eq!(sizes, vec![Ok((32, 16)), Ok((64, 32))], "each grab arrives at its requested size, none refused");
    }

    /// A gseq at scale=0.5 point-sampled frames the queue had not halved, so unchanged text
    /// flipped between two looks (2026-11-17).
    #[test]
    fn a_grabs_pixels_do_not_depend_on_queue_halving() {
        in_own_process!(a_grabs_pixels_do_not_depend_on_queue_halving);
        let _lock = grab_test_lock();
        start_encoder().unwrap();
        let stride = 67 * 4 + 12;
        let mut pixels = vec![0u8; stride * 35];
        for y in 0..35 {
            for x in 0..67 {
                for c in 0..4 {
                    pixels[y * stride + x * 4 + c] = ((x * 37 + y * 101 + c * 59) ^ (x * y)) as u8;
                }
            }
        }
        let mut grabs = Vec::new();
        for i in 0..2 {
            let (tx, rx) = sync_channel(1);
            let sink = GrabSink {
                encoding: Arc::new(AtomicBool::new(false)),
                id: GRAB_ID_BASE + (1 << 40) + 2 + i as u64,
                window: None,
                requested_at: Instant::now(),
                scale: 0.25,
                raw_output: true,
                cancelled: Arc::new(AtomicBool::new(false)),
                tx,
                _permit: try_acquire_grab_slot().expect("a free grab slot"),
            };
            if i == 0 { GRAB_BYTES.fetch_add(GRAB_QUEUE_BUDGET_BYTES, Ordering::Relaxed); }
            submit_encode(
                EncodeJob {
                    sink,
                    width: 67,
                    height: 35,
                    pixels: crate::HostBuf::from_vec(pixels.clone()),
                    stride,
                    order: GrabOrder::Bgra,
                    origin: GrabOrigin::BottomLeft,
                    capture_ms: 0.0,
                    backend_png: false,
                    bytes: None,
                },
                true,
            );
            let grabbed = rx.recv_timeout(Duration::from_secs(10));
            if i == 0 { GRAB_BYTES.fetch_sub(GRAB_QUEUE_BUDGET_BYTES, Ordering::Relaxed); }
            grabs.push(grabbed.expect("the grab is answered").expect("the grab succeeds"));
        }
        let size = "a grab's size does not depend on whether the queue halved it";
        assert_eq!((grabs[0].width, grabs[0].height), (16, 8), "{size}");
        assert_eq!((grabs[1].width, grabs[1].height), (16, 8), "{size}");
        assert_eq!(grabs[0].data, grabs[1].data, "a grab's pixels do not depend on whether the queue halved it");
    }

    /// A series of any length, over any span, is paced through the grab window; only the gap
    /// between frames is bounded.
    #[test]
    fn parse_frames_args_accepts_series_over_64_and_over_60s_span() {
        for (args, n, every_ms) in [("n=65 fps=125", 65, 8), ("n=65 fps=1", 65, 1000), ("n=1000 fps=0.1", 1000, 10_000), ("once=1", 1, 0)] {
            let parsed = match parse_frames_args(args) {
                Ok(parsed) => parsed,
                Err(why) => panic!("{args}: {why}"),
            };
            assert_eq!((parsed.n, parsed.every), (Some(n), Duration::from_millis(every_ms)), "{args}");
        }
        for (args, names) in [("n=0", "positive"), ("n=2 fps=200", "8..=60000 ms"), ("n=2 fps=0.01", "8..=60000 ms")] {
            let Err(why) = parse_frames_args(args) else { panic!("{args} is refused") };
            assert!(why.contains(names), "{args}: {why}");
        }
    }

    /// A 65th grab in flight waits for a slot (logging once per episode) instead of being
    /// refused; it times out only at its deadline and gives up when its client is gone.
    #[test]
    fn concurrent_65th_grab_waits_for_slot_logs_once_and_completes() {
        in_own_process!(concurrent_65th_grab_waits_for_slot_logs_once_and_completes);
        let _lock = grab_test_lock();
        crate::Cx::init_log();
        assert!(wait_for_no_pending_grabs(), "another test left grab slots held");
        let mut held: Vec<GrabPermit> = (0..GRAB_IN_FLIGHT_LIMIT).map(|_| try_acquire_grab_slot().expect("a free grab slot")).collect();
        assert_eq!(PENDING_GRABS.load(Ordering::SeqCst), GRAB_IN_FLIGHT_LIMIT);
        assert!(try_acquire_grab_slot().is_none(), "the window is full");
        GRAB_SLOTS.saturated_logged.store(false, Ordering::SeqCst);
        let cursor = crate::log_ring::read_since(0, 0).newest;

        // the window's own wait, without the JIT's extension: in a JIT test process the other
        // tests' compiles would extend an expired wait again and again
        let waiter = || std::thread::spawn(|| wait_for_grab_slot(Instant::now() + Duration::from_secs(5), || false, || false));
        let (w65, w66) = (waiter(), waiter());
        let until = Instant::now() + Duration::from_secs(5);
        while GRAB_SLOTS.waiters.load(Ordering::SeqCst) < 2 {
            assert!(Instant::now() < until, "both waiters wait");
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(50));
        assert!(!w65.is_finished() && !w66.is_finished(), "both block while 64 are held");
        assert_eq!(wait_for_grab_slot(Instant::now() + Duration::from_millis(30), || false, || false).err(), Some(AcquireError::TimedOut));
        let extensions = std::cell::Cell::new(0);
        let extended = wait_for_grab_slot(Instant::now(), || extensions.get() == 1, || { extensions.set(extensions.get() + 1); true });
        assert_eq!((extended.err(), extensions.get()), (Some(AcquireError::Cancelled), 1), "an expired wait asks once to go on, and goes on");
        assert_eq!(wait_for_grab_slot(Instant::now() + Duration::from_secs(5), || true, || false).err(), Some(AcquireError::Cancelled));

        held.truncate(GRAB_IN_FLIGHT_LIMIT - 2);
        let p65 = w65.join().unwrap().expect("#65 gets a slot");
        let p66 = w66.join().unwrap().expect("#66 gets a slot");
        assert_eq!(PENDING_GRABS.load(Ordering::SeqCst), GRAB_IN_FLIGHT_LIMIT);
        drop((p65, p66));
        drop(held);
        assert_eq!(PENDING_GRABS.load(Ordering::SeqCst), 0);
        assert!(!GRAB_SLOTS.saturated_logged.load(Ordering::SeqCst), "the episode is over");

        // logging is asynchronous: wait for a line logged after the episode
        let sentinel = format!("grab window test sentinel {}", NEXT_ID.fetch_add(1, Ordering::Relaxed));
        crate::log!("{sentinel}");
        let until = Instant::now() + Duration::from_secs(5);
        let lines = loop {
            let lines = crate::log_ring::read_since(cursor, crate::log_ring::CAP).lines;
            if lines.iter().any(|line| line.text.contains(&sentinel)) {
                break lines;
            }
            assert!(Instant::now() < until, "the sentinel reaches the log ring");
            std::thread::sleep(Duration::from_millis(1));
        };
        let full = lines.iter().filter(|line| line.text.contains("grab window full (64 in flight)")).count();
        assert_eq!(full, 1, "one log line per saturation episode");
    }

    /// `frames n=65` arms its series in chunks of at most the series window, each joining the
    /// same series on the UI side, with its cadence kept across chunks.
    #[test]
    fn run_frames_paces_65_frame_series_through_sliding_window() {
        in_own_process!(run_frames_paces_65_frame_series_through_sliding_window);
        use makepad_remote::conn::{SendError, CLOSE_NORMAL};
        use std::sync::mpsc::RecvTimeoutError;
        let _lock = grab_test_lock();
        assert!(wait_for_no_pending_grabs(), "another test left grab slots held");
        let window = 8765;
        let args = parse_frames_args(&format!("window={window} codec=raw n=65 fps=125")).unwrap();
        assert_eq!(args.every, Duration::from_millis(8));
        let records = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let closed = Arc::new(Mutex::new(None::<(u16, String)>));
        let out = FramesOut {
            send: {
                let records = records.clone();
                Box::new(move |record: Vec<u8>, _wait: bool| {
                    records.lock().unwrap().push(record);
                    true
                })
            },
            try_send: Box::new(|_: Vec<u8>| -> Result<(), SendError> { Ok(()) }),
            close: {
                let closed = closed.clone();
                Box::new(move |code: u16, why: &str| {
                    closed.lock().unwrap().get_or_insert((code, why.to_string()));
                })
            },
            try_recv: Box::new(|| -> Result<makepad_remote::Event, bool> { Err(true) }),
        };
        let (ui, cmds) = LocalGrabQueue::channel();
        let producer = std::thread::spawn(move || run_frames_with(args, out, ui));
        // stand in for the UI thread: take each chunk, answer it and read its grabs back
        let (mut chunks, mut dues, mut armed, mut peak_pending) = (Vec::new(), Vec::new(), 0usize, 0usize);
        loop {
            let (requested_window, series, grabs, tx) = match cmds.recv_timeout(Duration::from_secs(60)) {
                Ok(Cmd::Grab { window, series, grabs, tx, .. }) => (window, series, grabs, tx),
                Ok(Cmd::CancelGrabs(ids)) => panic!("unexpected cancellation of grabs {ids:?}"),
                Ok(_) => panic!("expected a grab for the frame series"),
                Err(RecvTimeoutError::Timeout) => panic!("timed out waiting for the frame series"),
                Err(RecvTimeoutError::Disconnected) => break,
            };
            assert_eq!(requested_window, Some(window));
            // the series asks while it waits for this answer: what it armed and has not sent
            armed += grabs.len();
            peak_pending = peak_pending.max(armed - records.lock().unwrap().len());
            chunks.push((series, grabs.len()));
            dues.extend(grabs.iter().map(|grab| grab.1));
            assert!(tx.send(Reply::Ok).is_ok());
            for (id, _) in grabs {
                let sink = grab_sinks().lock().unwrap().remove(&id).expect("an armed grab has a sink");
                submit_encode(tiny_grab_job(sink), true);
            }
        }
        producer.join().unwrap();
        assert_eq!(closed.lock().unwrap().clone(), Some((CLOSE_NORMAL, String::new())));
        let records = records.lock().unwrap();
        assert_eq!(records.len(), 65);
        for (index, record) in records.iter().enumerate() {
            let record = makepad_remote::frames::decode_record(record).unwrap();
            assert_eq!(record.num("seq"), Some(index as f64));
            assert_eq!((record.num("w"), record.num("h")), (Some(2.0), Some(2.0)));
        }
        assert!(chunks.len() >= 2, "{chunks:?}");
        let series = chunks[0].0;
        assert_ne!(series, 0, "a series has an id");
        assert!(chunks.iter().all(|&(s, len)| s == series && (1..=GRAB_SERIES_WINDOW).contains(&len)), "{chunks:?}");
        assert_eq!(dues.len(), 65);
        assert!(dues.windows(2).all(|pair| pair[1] - pair[0] == Duration::from_millis(8)), "the cadence holds across chunks");
        assert!((2..=GRAB_SERIES_WINDOW).contains(&peak_pending), "{peak_pending}");
        assert!(wait_for_no_pending_grabs(), "every slot is released");
    }

    /// The encoder queue is unbounded: a burst past the grab window is encoded, never refused.
    #[test]
    fn submit_encode_never_refuses_when_encoder_channel_receives_65_jobs() {
        in_own_process!(submit_encode_never_refuses_when_encoder_channel_receives_65_jobs);
        let _lock = grab_test_lock();
        assert!(wait_for_no_pending_grabs(), "another test left grab slots held");
        start_encoder().unwrap();
        let replies: Vec<_> = (0..GRAB_IN_FLIGHT_LIMIT + 1)
            .map(|_| {
                let (tx, rx) = sync_channel(1);
                let sink = GrabSink {
                    encoding: Arc::new(AtomicBool::new(false)),
                    id: GRAB_ID_BASE + NEXT_ID.fetch_add(1, Ordering::Relaxed),
                    window: None,
                    requested_at: Instant::now(),
                    scale: 1.0,
                    raw_output: true,
                    cancelled: Arc::new(AtomicBool::new(false)),
                    tx,
                    _permit: burst_permit(),
                };
                submit_encode(tiny_grab_job(sink), true);
                rx
            })
            .collect();
        for (index, rx) in replies.iter().enumerate() {
            match rx.recv_timeout(Duration::from_secs(10)).expect("the grab is answered") {
                Ok(grabbed) => assert_eq!((grabbed.width, grabbed.height), (2, 2), "grab {index}"),
                Err(why) => panic!("grab {index} refused: {why}"),
            }
        }
        assert!(wait_for_no_pending_grabs(), "every slot is released");
    }

    #[test]
    fn an_apps_remote_endpoint_only_narrows_the_request() {
        let asks = || [Request::Off, Request::Local, Request::On, Request::Refused("a port".into())];
        assert_eq!(asks().map(|request| RemoteEndpoint::AsAsked.narrow(request)), asks(), "the default honours every ask");
        let agent_only = asks().map(|request| RemoteEndpoint::AgentOnly.narrow(request));
        assert_eq!(agent_only, [Request::Off, Request::Off, Request::On, Request::Refused("a port".into())],
            "AgentOnly drops the ordinary launch's ask and keeps the agent's");
        assert!(asks().into_iter().all(|request| RemoteEndpoint::Never.narrow(request) == Request::Off),
            "Never opens nothing, and a refused form does not end the app");
    }
