use super::clipboard::{read_fd_bytes_limited, select_wayland_text_and_png_mimes};
use super::dmabuf_pod::{
    build_buffers_param_pod, build_enum_format_dmabuf_linear_pod, build_enum_format_pod,
    build_meta_cursor_param_pod, build_meta_damage_param_pod, build_meta_header_param_pod,
    copy_from_wc_memory, unpremultiply_rgba,
};
use super::frames::{
    classify_pipewire_video_buffer, pipewire_max_fps_for_target_with, push_latest_frame,
    select_latest_valid_video_buffer, validate_pipewire_chunk, wake_for_cursor_update,
    PipeWireFramePacer, PipeWireVideoSkipReason,
};
use super::input::normalize_pointer_coords;
use super::monitors::{parse_mutter_monitors, RawLogicalMonitor, RawMutterMode, RawMutterMonitor};
use super::portal::{initial_portal_stream_index, match_portal_streams_to_monitors};
use super::recovery::{apply_prepare_for_sleep, recovery_backoff_secs};
use super::runtime::WaylandRuntime;
use super::tokens::{
    classify_portal_start_error, clear_restore_token, handle_portal_token_after_start,
    is_transient_inhibit_error, load_restore_token, save_restore_token, PortalStartFailureKind,
};
use super::unlock::{parse_cgroup_session_id, should_hop_to_user_manager};
use super::*;
use anyhow::anyhow;
use localdesk_core::{
    CaptureAvailabilityState, CursorUpdate, InputInjector, RawFrame, ScreenCapturer,
};
use localdesk_proto::{
    should_prefer_clipboard_image_over_text, unix_now_us, InputEvent, PixelFormat,
};
use pipewire as pw;
use pw::spa;
use spa::pod::Pod;
use std::fs;
use std::io::Write;
use std::os::fd::OwnedFd;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

    #[test]
    fn restore_token_save_load_clear_roundtrip() {
        let unique = format!(
            "localdesk-test-token-{}-{}.txt",
            std::process::id(),
            unix_now_us()
        );
        let dir = std::env::temp_dir().join(format!("localdesk-test-{}", std::process::id()));
        let path = dir.join(unique);

        assert_eq!(load_restore_token(&path), None);
        save_restore_token(&path, "  tok_abc_123 \n").expect("save token");
        assert_eq!(load_restore_token(&path).as_deref(), Some("tok_abc_123"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).expect("stat token").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        clear_restore_token(&path);
        assert_eq!(load_restore_token(&path), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn transient_inhibit_error_preserves_restore_token() {
        let dir = std::env::temp_dir().join(format!("localdesk-test-inhibit-{}", std::process::id()));
        let path = dir.join("token.txt");
        save_restore_token(&path, "valid_tok_xyz").expect("save token");

        let inhibit_err = anyhow!(
            "Failed to create remote desktop session: GDBus.Error:org.freedesktop.DBus.Error.Failed: Session creation inhibited"
        )
        .context("start RemoteDesktop portal prompt");
        assert!(is_transient_inhibit_error(&inhibit_err));
        if !is_transient_inhibit_error(&inhibit_err) {
            clear_restore_token(&path);
        }
        assert_eq!(load_restore_token(&path).as_deref(), Some("valid_tok_xyz"));

        let cancelled_err = anyhow!("Portal request was cancelled");
        assert!(!is_transient_inhibit_error(&cancelled_err));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recovery_backoff_doubles_and_caps_at_15s() {
        assert_eq!(recovery_backoff_secs(0), 1);
        assert_eq!(recovery_backoff_secs(1), 2);
        assert_eq!(recovery_backoff_secs(2), 4);
        assert_eq!(recovery_backoff_secs(3), 8);
        assert_eq!(recovery_backoff_secs(4), 15);
        assert_eq!(recovery_backoff_secs(10), 15);
    }

    #[test]
    fn invalidation_deduplicates_and_ignores_stale_generation() {
        let rt = WaylandRuntime::new_for_test(2, true);
        assert!(!rt.invalidate(1, "stale old gen"));
        assert!(rt.available.load(Ordering::Acquire));

        assert!(rt.invalidate(2, "Session::Closed"));
        assert!(!rt.available.load(Ordering::Acquire));
        assert!(!rt.invalidate(2, "duplicate input failure"));
    }

    fn test_injector() -> WaylandInputInjector {
        WaylandInputInjector::new(WaylandRuntime::new_for_test(1, true))
    }

    fn input_channel(injector: &WaylandInputInjector) -> mpsc::UnboundedReceiver<InputEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        *injector.runtime.active_input_tx.lock().unwrap() = Some(tx);
        rx
    }

    fn key(pressed: bool) -> InputEvent {
        InputEvent::Key { scancode: 4, pressed }
    }

    #[test]
    fn wayland_input_rejects_missing_or_closed_queue() {
        let mut injector = test_injector();
        assert!(injector.inject(&key(true)).is_err());
        assert_eq!(injector.tracker.active_count(), 0);
        drop(input_channel(&injector));
        assert!(injector.inject(&key(true)).is_err());
        assert_eq!(injector.tracker.active_count(), 0);
        injector.release_all().unwrap();
    }

    #[test]
    fn wayland_input_keeps_failed_releases_for_retry() {
        let mut injector = test_injector();
        let mut rx = input_channel(&injector);
        injector.inject(&key(true)).unwrap();
        assert_eq!(rx.try_recv().unwrap(), key(true));
        drop(rx);
        assert!(injector.inject(&key(false)).is_err());
        assert!(injector.inject(&InputEvent::ReleaseAll).is_err());
        assert_eq!(injector.tracker.pending_releases(), [key(false)]);

        let mut rx = input_channel(&injector);
        injector.release_all().unwrap();
        injector.release_all().unwrap();
        assert_eq!(rx.try_recv().unwrap(), key(false));
        assert!(rx.is_empty());
        assert_eq!(injector.tracker.active_count(), 0);
    }

    #[test]
    fn wayland_input_never_replays_old_releases_into_a_new_portal_session() {
        let button = |pressed| InputEvent::MouseButton {
            button: localdesk_proto::MouseButton::Left,
            pressed,
        };
        let mut injector = test_injector();
        let mut old = input_channel(&injector);
        injector.inject(&key(true)).unwrap();
        injector.inject(&button(true)).unwrap();
        assert_eq!(old.try_recv().unwrap(), key(true));
        assert_eq!(old.try_recv().unwrap(), button(true));

        assert!(injector.runtime.invalidate_current("test session closed"));
        assert!(injector.release_all().is_err());
        assert!(old.is_empty());
        injector.runtime.generation.fetch_add(1, Ordering::AcqRel);
        let mut new = input_channel(&injector);
        assert!(injector.inject(&key(true)).is_err());
        injector.runtime.available.store(true, Ordering::Release);

        // Host retries individual releases before calling the injector's bulk cleanup.
        injector.inject(&key(false)).unwrap();
        injector.release_all().unwrap();
        injector.inject(&button(false)).unwrap();
        assert!(new.is_empty());

        injector.inject(&button(true)).unwrap();
        injector.release_all().unwrap();
        assert_eq!(new.try_recv().unwrap(), button(true));
        assert_eq!(new.try_recv().unwrap(), button(false));
        assert!(new.is_empty());
    }

    #[test]
    fn gdm_verifier_state_handles_happy_path_errors_and_other_services() {
        let mut st = GdmVerifierState::new();
        assert_eq!(
            st.handle_signal(GdmSignal::SecretInfoQuery("gdm-fingerprint")),
            GdmStep::WaitMore
        );
        assert_eq!(
            st.handle_signal(GdmSignal::SecretInfoQuery("gdm-password")),
            GdmStep::AnswerPassword
        );
        assert_eq!(
            st.handle_signal(GdmSignal::VerificationComplete("gdm-password")),
            GdmStep::Complete
        );

        let mut bad = GdmVerifierState::new();
        assert_eq!(
            bad.handle_signal(GdmSignal::SecretInfoQuery("gdm-password")),
            GdmStep::AnswerPassword
        );
        assert_eq!(
            bad.handle_signal(GdmSignal::Problem("gdm-password", "Sorry, password authentication didn't work.")),
            GdmStep::WaitMore
        );
        assert_eq!(
            bad.handle_signal(GdmSignal::SecretInfoQuery("gdm-password")),
            GdmStep::CancelAndFail("Sorry, password authentication didn't work.".to_string())
        );

        let mut fail = GdmVerifierState::new();
        assert_eq!(
            fail.handle_signal(GdmSignal::VerificationFailed("gdm-password")),
            GdmStep::Fail("authentication failed (invalid password)".to_string())
        );

        let mut unavail = GdmVerifierState::new();
        assert_eq!(
            unavail.handle_signal(GdmSignal::ServiceUnavailable("gdm-password", "locked out")),
            GdmStep::Fail("locked out".to_string())
        );
    }

    #[test]
    fn cgroup_session_id_and_hop_detection_handles_ssh_and_user_manager() {
        assert_eq!(
            parse_cgroup_session_id("0::/user.slice/user-1000.slice/session-66.scope\n"),
            Some("66".to_string())
        );
        assert_eq!(
            parse_cgroup_session_id(
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/run-123.service\n"
            ),
            None
        );
        assert_eq!(
            parse_cgroup_session_id("1:name=systemd:/user.slice/user-1000.slice/session-2.scope\n"),
            Some("2".to_string())
        );
        assert_eq!(
            parse_cgroup_session_id("0::/user.slice/user-1000.slice/session-.scope\n"),
            None
        );

        assert!(!should_hop_to_user_manager(None, Some("2")));
        assert!(!should_hop_to_user_manager(None, None));
        assert!(should_hop_to_user_manager(Some("66"), Some("2")));
        assert!(!should_hop_to_user_manager(Some("2"), Some("2")));
        assert!(should_hop_to_user_manager(Some("66"), None));
    }

    #[test]
    fn bug1_push_latest_frame_drops_stale_frames_and_recycles_buffers() {
        let latest = (Mutex::new(None), Condvar::new());
        let recycled = Mutex::new(Vec::new());
        for seq in 0..5u64 {
            let mut data = vec![seq as u8; 64];
            data.reserve(128);
            push_latest_frame(
                &latest,
                &recycled,
                RawFrame {
                    seq,
                    width: 4,
                    height: 4,
                    stride: 16,
                    format: PixelFormat::Bgra,
                    data,
                    dirty_rects: Vec::new(),
                    capture_us: seq * 1000,
                },
            );
        }
        let guard = latest.0.lock().unwrap();
        let kept = guard.as_ref().expect("latest frame present");
        assert_eq!(kept.seq, 4, "stale queued frames must be dropped in favor of latest");
        let pool = recycled.lock().unwrap();
        assert_eq!(pool.len(), 2, "displaced buffers recycled up to cap=2");
    }

    #[test]
    fn bug16_confirm_screen_unlocked_verifies_screensaver_transition() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut locked_polls = 0usize;
            let ok = confirm_screen_unlocked_with(5, Duration::from_millis(1), || {
                locked_polls += 1;
                let still_locked = locked_polls < 3;
                async move { Ok(still_locked) }
            })
            .await;
            assert!(ok.is_ok());
            assert_eq!(locked_polls, 3);

            let still_locked = confirm_screen_unlocked_with(3, Duration::from_millis(1), || async {
                Ok(true)
            })
            .await;
            assert!(
                still_locked.is_err(),
                "must fail if ScreenSaver stays locked after GDM reauth"
            );
        });
    }

    #[test]
    fn bug17_enum_format_pod_deserializes_exact_max_framerate() {
        for &fps in &[1u32, 30, 60, 120] {
            let pod_bytes = build_enum_format_pod(fps).expect("serialize EnumFormat Pod");
            assert!(Pod::from_bytes(&pod_bytes).is_some());
            let (_, val) = spa::pod::deserialize::PodDeserializer::deserialize_any_from(&pod_bytes)
                .expect("deserialize EnumFormat Pod");
            let spa::pod::Value::Object(obj) = val else {
                panic!("expected Pod Object");
            };
            let max_fr_prop = obj
                .properties
                .iter()
                .find(|p| p.key == spa::param::format::FormatProperties::VideoMaxFramerate.as_raw())
                .expect("VideoMaxFramerate property");
            let spa::pod::Value::Choice(spa::pod::ChoiceValue::Fraction(choice)) = &max_fr_prop.value else {
                panic!("expected Fraction Choice");
            };
            let spa::utils::ChoiceEnum::Range { default, min, max } = choice.1 else {
                panic!("expected Range choice");
            };
            assert_eq!(default, spa::utils::Fraction { num: fps, denom: 1 });
            assert_eq!(min, spa::utils::Fraction { num: 1, denom: 1 });
            assert_eq!(max, spa::utils::Fraction { num: fps, denom: 1 });
        }
    }

    #[test]
    fn bug25_meta_cursor_pod_covers_mutter_and_unpremultiply_exhaustive_65536() {
        let cursor_pod = build_meta_cursor_param_pod().expect("serialize MetaCursor Pod");
        assert!(Pod::from_bytes(&cursor_pod).is_some());
        let (_, val) = spa::pod::deserialize::PodDeserializer::deserialize_any_from(&cursor_pod)
            .expect("deserialize MetaCursor Pod");
        let spa::pod::Value::Object(obj) = val else {
            panic!("expected Pod Object");
        };
        let size_prop = obj
            .properties
            .iter()
            .find(|p| p.key == spa::sys::SPA_PARAM_META_size)
            .expect("SPA_PARAM_META_size property");
        let spa::pod::Value::Choice(spa::pod::ChoiceValue::Int(choice)) = &size_prop.value else {
            panic!("expected Int Choice");
        };
        let spa::utils::ChoiceEnum::Range { max, .. } = choice.1 else {
            panic!("expected Int Range");
        };
        assert!(
            max >= 589_872,
            "MetaCursor max={max} must accommodate Mutter 384x384 RGBA (589,872 B)"
        );

        let damage_pod = build_meta_damage_param_pod().expect("serialize MetaVideoDamage Pod");
        assert!(Pod::from_bytes(&damage_pod).is_some());

        // Exhaustive 256 x 256 (channel, alpha) property check on unpremultiply_rgba.
        for a in 0u8..=255 {
            for c in 0u8..=255 {
                let mut buf = [c, 0, 255 - c, a];
                unpremultiply_rgba(&mut buf);
                assert_eq!(buf[3], a);
                if a == 0 || a == 255 {
                    assert_eq!(buf[0], c);
                } else {
                    assert!(buf[0] >= c, "unpremultiplied channel cannot shrink: c={c}, a={a}");
                }
            }
        }
    }

    #[test]
    fn counterexamples_validate_pipewire_chunk_and_input_validation() {
        // Chunk offset + size overflow must not wrap around.
        assert_eq!(
            validate_pipewire_chunk(100, 100, usize::MAX - 10, 20, 400, 40_000),
            None
        );
        assert_eq!(validate_pipewire_chunk(100, 100, 0, 40_000, -400, 40_000), None);
        assert_eq!(validate_pipewire_chunk(100, 100, 0, 40_000, 200, 40_000), None);
        assert_eq!(validate_pipewire_chunk(0, 100, 0, 40_000, 400, 40_000), None);
        assert_eq!(
            validate_pipewire_chunk(100, 100, 0, 40_000, 400, 40_000),
            Some((400, 40_000))
        );

        // Non-finite coordinates and extreme wheel deltas never panic or NaN-propagate.
        assert_eq!(normalize_pointer_coords(f32::NAN, 0.5, 1920, 1080), None);
        assert_eq!(normalize_pointer_coords(0.5, f32::INFINITY, 1920, 1080), None);
        assert_eq!(normalize_pointer_coords(0.5, 0.5, 1920, 1080), Some((960.0, 540.0)));
        assert_eq!(i32::MIN.saturating_neg(), i32::MAX);
    }

    #[test]
    fn copy_from_wc_memory_matches_slice_across_alignments() {
        let backing: Vec<u8> = (0usize..65_600)
            .map(|i| ((i.wrapping_mul(131) ^ (i >> 5)) & 0xff) as u8)
            .collect();
        let mut dst = Vec::new();
        for offset in 0..32usize {
            for &len in &[0usize, 1, 15, 31, 32, 33, 63, 257, 65_537] {
                let src = &backing[offset..offset + len];
                copy_from_wc_memory(src, &mut dst);
                assert_eq!(dst.as_slice(), src, "mismatch at offset={offset} len={len}");
            }
        }
    }

    #[test]
    fn dmabuf_enum_format_and_buffers_pods_serialize_cleanly() {
        assert_eq!(pipewire_max_fps_for_target_with(60, false, None), 60);
        assert_eq!(pipewire_max_fps_for_target_with(120, false, None), 120);
        assert_eq!(pipewire_max_fps_for_target_with(60, true, None), 60);
        assert_eq!(pipewire_max_fps_for_target_with(60, false, Some(75)), 75);

        let dmabuf_pod =
            build_enum_format_dmabuf_linear_pod(60).expect("serialize DMA-BUF EnumFormat");
        assert!(Pod::from_bytes(&dmabuf_pod).is_some());
        let (_, val) = spa::pod::deserialize::PodDeserializer::deserialize_any_from(&dmabuf_pod)
            .expect("deserialize DMA-BUF EnumFormat");
        let spa::pod::Value::Object(obj) = val else {
            panic!("expected Pod Object");
        };
        assert!(
            obj.properties
                .iter()
                .any(|p| p.key == spa::param::format::FormatProperties::VideoModifier.as_raw()),
            "DMA-BUF EnumFormat Pod must advertise VideoModifier"
        );

        for allow_dmabuf in [false, true] {
            let buf_pod = build_buffers_param_pod(allow_dmabuf).expect("serialize Buffers Pod");
            assert!(Pod::from_bytes(&buf_pod).is_some());
        }
    }

    #[test]
    fn pipewire_frame_pacer_hits_exact_60fps_across_72hz_144hz_60hz_and_idle() {
        let base = Instant::now();

        // 72 Hz (13,888 us/frame) over 600 source ticks (~8.33s) -> ~500 emitted (60.0 fps).
        let mut p72 = PipeWireFramePacer::new(60);
        let mut t = base;
        let mut emitted = 0usize;
        for i in 0..600u64 {
            t = base + Duration::from_micros(i * 13_888);
            if p72.should_emit(t) {
                emitted += 1;
            }
        }
        assert!(
            (499..=501).contains(&emitted),
            "expected ~500 emitted at 72Hz->60fps, got {emitted}"
        );

        // 144 Hz (6,944 us/frame) over 1200 source ticks (~8.33s) -> ~500 emitted (60.0 fps)
        // with consecutive inter-frame jitter <= 7.0 ms (half of 72 Hz's 13.9 ms step).
        let mut p144 = PipeWireFramePacer::new(60);
        emitted = 0;
        let mut p144_emit_times = Vec::with_capacity(505);
        for i in 0..1200u64 {
            t = base + Duration::from_micros(i * 6_944);
            if p144.should_emit(t) {
                emitted += 1;
                p144_emit_times.push(t);
            }
        }
        assert!(
            (499..=501).contains(&emitted),
            "expected ~500 emitted at 144Hz->60fps, got {emitted}"
        );
        let max_144_jitter_us = p144_emit_times
            .windows(3)
            .map(|w| {
                let d1 = w[1].duration_since(w[0]).as_micros() as u64;
                let d2 = w[2].duration_since(w[1]).as_micros() as u64;
                d1.abs_diff(d2)
            })
            .max()
            .unwrap_or(0);
        assert!(
            max_144_jitter_us <= 7_000,
            "expected 144Hz->60fps max consecutive jitter <= 7000us, got {max_144_jitter_us}us"
        );

        // 120 Hz (8,333 us/frame) over 600 source ticks (5.0s) -> 300 emitted (60.0 fps) with ~0 jitter.
        let mut p120 = PipeWireFramePacer::new(60);
        let mut p120_emit_times = Vec::with_capacity(300);
        for i in 0..600u64 {
            t = base + Duration::from_micros(i * 8_333);
            if p120.should_emit(t) {
                p120_emit_times.push(t);
            }
        }
        assert_eq!(p120_emit_times.len(), 300);
        let max_120_jitter_us = p120_emit_times
            .windows(3)
            .map(|w| {
                let d1 = w[1].duration_since(w[0]).as_micros() as u64;
                let d2 = w[2].duration_since(w[1]).as_micros() as u64;
                d1.abs_diff(d2)
            })
            .max()
            .unwrap_or(0);
        assert!(
            max_120_jitter_us <= 100,
            "expected 120Hz->60fps max consecutive jitter <= 100us, got {max_120_jitter_us}us"
        );

        // 60 Hz with deterministic +-1,000 us jitter over 300 ticks -> >= 299 emitted.
        let mut p60 = PipeWireFramePacer::new(60);
        emitted = 0;
        for i in 0..300u64 {
            let jitter: i64 = match i % 3 {
                0 => 0,
                1 => -1_000,
                _ => 1_000,
            };
            let ts_us = (i as i64 * 16_667 + jitter).max(0) as u64;
            t = base + Duration::from_micros(ts_us);
            if p60.should_emit(t) {
                emitted += 1;
            }
        }
        assert!(
            emitted >= 299,
            "expected >=299 emitted at jittered 60Hz, got {emitted}"
        );

        // 48 Hz (20,833 us/frame) -> all 300 emitted.
        let mut p48 = PipeWireFramePacer::new(60);
        emitted = 0;
        for i in 0..300u64 {
            t = base + Duration::from_micros(i * 20_833);
            if p48.should_emit(t) {
                emitted += 1;
            }
        }
        assert_eq!(emitted, 300, "48 Hz stream must never drop frames");

        // After 500ms idle gap, first frame emits immediately and next 60 ticks @ 72Hz emit ~50 (no catch-up burst).
        let after_idle = t + Duration::from_millis(500);
        assert!(p48.should_emit(after_idle), "first frame after idle must emit immediately");
        let mut post_idle = 0usize;
        for i in 1..=60u64 {
            if p48.should_emit(after_idle + Duration::from_micros(i * 13_888)) {
                post_idle += 1;
            }
        }
        assert!(
            (49..=51).contains(&post_idle),
            "expected ~50 emitted post-idle at 72Hz->60fps, got {post_idle}"
        );
    }

    #[test]
    fn parse_mutter_monitors_joins_current_mode_and_logical_layout() {
        let raw_monitors = vec![
            RawMutterMonitor {
                connector: "HDMI-1".to_string(),
                vendor: "AOC".to_string(),
                product: "2491W".to_string(),
                modes: vec![
                    RawMutterMode {
                        width: 1280,
                        height: 720,
                        refresh_hz: 60.0,
                        is_current: false,
                    },
                    RawMutterMode {
                        width: 1920,
                        height: 1080,
                        refresh_hz: 60.0,
                        is_current: true,
                    },
                ],
            },
            RawMutterMonitor {
                connector: "eDP-1".to_string(),
                vendor: "CSO".to_string(),
                product: "0x1504".to_string(),
                modes: vec![RawMutterMode {
                    width: 1920,
                    height: 1080,
                    refresh_hz: 144.003,
                    is_current: true,
                }],
            },
        ];
        let raw_logical = vec![
            RawLogicalMonitor {
                left: 1920,
                top: 0,
                scale: 1.0,
                is_primary: false,
                connectors: vec!["HDMI-1".to_string()],
            },
            RawLogicalMonitor {
                left: 0,
                top: 0,
                scale: 1.0,
                is_primary: true,
                connectors: vec!["eDP-1".to_string()],
            },
        ];

        let parsed = parse_mutter_monitors(&raw_monitors, &raw_logical);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].connector, "HDMI-1");
        assert_eq!((parsed[0].width, parsed[0].height), (1920, 1080));
        assert_eq!((parsed[0].left, parsed[0].top), (1920, 0));
        assert!(!parsed[0].is_primary);
        assert_eq!(parsed[1].connector, "eDP-1");
        assert!((parsed[1].refresh_hz - 144.003).abs() < 0.01);
        assert!(parsed[1].is_primary);
    }

    #[test]
    fn classify_portal_start_error_distinguishes_locked_transient_and_consent() {
        let locked_err = anyhow!("Session creation inhibited");
        assert_eq!(
            classify_portal_start_error(&locked_err, false),
            PortalStartFailureKind::Locked
        );
        let generic_while_locked = anyhow!("Portal request was cancelled");
        assert_eq!(
            classify_portal_start_error(&generic_while_locked, true),
            PortalStartFailureKind::Locked
        );

        let dbus_err = anyhow!("org.freedesktop.DBus.Error.ServiceUnknown: portal not started");
        assert_eq!(
            classify_portal_start_error(&dbus_err, false),
            PortalStartFailureKind::Transient
        );
        let pipewire_err = anyhow!("PipeWire stream disconnected before negotiation");
        assert_eq!(
            classify_portal_start_error(&pipewire_err, false),
            PortalStartFailureKind::Transient
        );

        let timeout_err =
            anyhow!("unattended RemoteDesktop portal start timed out waiting for silent restore_token approval");
        assert_eq!(
            classify_portal_start_error(&timeout_err, false),
            PortalStartFailureKind::ConsentRequired
        );
        let cancelled_err = anyhow!("Portal request was cancelled by user")
            .context("start RemoteDesktop portal prompt");
        assert_eq!(
            classify_portal_start_error(&cancelled_err, false),
            PortalStartFailureKind::ConsentRequired
        );
        let create_session_inhibited = anyhow!("Portal request failed: Other")
            .context("create RemoteDesktop portal session");
        assert_eq!(
            classify_portal_start_error(&create_session_inhibited, false),
            PortalStartFailureKind::Transient
        );
    }

    #[test]
    fn handle_portal_token_preserves_token_in_unattended_and_transient_cases() {
        let dir = std::env::temp_dir().join(format!("localdesk-test-preserve-{}", std::process::id()));
        let path = dir.join("rd_token.txt");
        save_restore_token(&path, "tok_keep_me").expect("save token");

        // Unattended mode NEVER deletes token even on ConsentRequired failure.
        handle_portal_token_after_start(
            None,
            Some(&path),
            true,
            true,
            true,
            Some(PortalStartFailureKind::ConsentRequired),
            "RemoteDesktop",
        );
        assert_eq!(load_restore_token(&path).as_deref(), Some("tok_keep_me"));

        // Interactive mode with Transient or Locked failure preserves token.
        handle_portal_token_after_start(
            None,
            Some(&path),
            true,
            true,
            false,
            Some(PortalStartFailureKind::Transient),
            "RemoteDesktop",
        );
        assert_eq!(load_restore_token(&path).as_deref(), Some("tok_keep_me"));

        handle_portal_token_after_start(
            None,
            Some(&path),
            true,
            true,
            false,
            Some(PortalStartFailureKind::Locked),
            "RemoteDesktop",
        );
        assert_eq!(load_restore_token(&path).as_deref(), Some("tok_keep_me"));

        // Interactive startup with ConsentRequired clears stale token.
        handle_portal_token_after_start(
            None,
            Some(&path),
            true,
            true,
            false,
            Some(PortalStartFailureKind::ConsentRequired),
            "RemoteDesktop",
        );
        assert_eq!(load_restore_token(&path), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_for_sleep_invalidates_active_session_and_resumes() {
        let rt = WaylandRuntime::new_for_test(3, true);
        assert_eq!(rt.availability_state(), CaptureAvailabilityState::Ready);

        apply_prepare_for_sleep(&rt, true);
        assert!(rt.sleeping.load(Ordering::Acquire));
        assert!(!rt.available.load(Ordering::Acquire));
        assert_eq!(
            rt.availability_state(),
            CaptureAvailabilityState::PortalNotReady
        );

        apply_prepare_for_sleep(&rt, false);
        assert!(!rt.sleeping.load(Ordering::Acquire));
    }

    #[test]
    fn parse_gdm_autologin_conf_handles_comments_and_sections() {
        let conf = r#"
# GDM configuration storage
[daemon]
# AutomaticLoginEnable = true
AutomaticLoginEnable=True
AutomaticLogin = xiaodan # inline comment

[security]
AutomaticLoginEnable=false
"#;
        let parsed = parse_gdm_autologin_conf(conf);
        assert!(parsed.enabled);
        assert_eq!(parsed.user.as_deref(), Some("xiaodan"));

        let disabled = parse_gdm_autologin_conf("[daemon]\nAutomaticLoginEnable=false\n");
        assert!(!disabled.enabled);
        assert_eq!(disabled.user, None);
    }

    #[test]
    fn match_portal_streams_to_monitors_disambiguates_same_size_by_position_and_fallbacks() {
        let mutter = vec![
            WaylandMonitorInfo {
                index: 0,
                connector: "HDMI-1".to_string(),
                vendor: "AOC".to_string(),
                product: "2491W".to_string(),
                width: 1920,
                height: 1080,
                refresh_hz: 60.0,
                left: 0,
                top: 0,
                scale: 1.0,
                is_primary: false,
            },
            WaylandMonitorInfo {
                index: 1,
                connector: "eDP-1".to_string(),
                vendor: "CMN".to_string(),
                product: "0x1760".to_string(),
                width: 1920,
                height: 1080,
                refresh_hz: 144.0,
                left: 1920,
                top: 0,
                scale: 1.0,
                is_primary: true,
            },
        ];
        // Reversed portal order with same 1920x1080 sizes, disambiguated by (left, top).
        let streams = vec![
            (121, Some((1920, 1080)), Some((1920, 0))),
            (122, Some((1920, 1080)), Some((0, 0))),
        ];
        let matched = match_portal_streams_to_monitors(&streams, &mutter);
        assert_eq!(matched.len(), 2);
        assert_eq!(matched[0].name, "eDP-1");
        assert!(matched[0].is_primary);
        assert_eq!(matched[1].name, "HDMI-1");
        assert!(!matched[1].is_primary);
        assert_eq!(initial_portal_stream_index(&matched), 0);

        // When primary is second in stream order, initial index selects it.
        let flipped = vec![matched[1].clone(), matched[0].clone()];
        assert_eq!(initial_portal_stream_index(&flipped), 1);

        let fallback = match_portal_streams_to_monitors(&[(99, Some((2560, 1440)), None)], &[]);
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0].name, "Monitor 1");
        assert!(fallback[0].is_primary);
        assert_eq!(fallback[0].width, 2560);
    }

    #[test]
    fn read_fd_bytes_limited_enforces_cap_and_reads_png() {
        use std::os::unix::io::{FromRawFd, IntoRawFd};

        let make_pipe_with = |data: &[u8]| -> OwnedFd {
            let (rx, mut tx) = std::io::pipe().unwrap();
            let data = data.to_vec();
            std::thread::spawn(move || {
                let _ = tx.write_all(&data);
            });
            unsafe { OwnedFd::from_raw_fd(rx.into_raw_fd()) }
        };

        let mut png = localdesk_proto::PNG_SIGNATURE.to_vec();
        png.extend_from_slice(&[1, 2, 3, 4, 5, 6]);
        let fd_ok = make_pipe_with(&png);
        assert_eq!(read_fd_bytes_limited(fd_ok, 1024).unwrap(), Some(png));

        let fd_over = make_pipe_with(&[0x42u8; 64]);
        assert_eq!(read_fd_bytes_limited(fd_over, 32).unwrap(), None);

        let fd_empty = make_pipe_with(&[]);
        assert_eq!(read_fd_bytes_limited(fd_empty, 32).unwrap(), None);
    }

    #[test]
    fn wayland_mime_selection_and_image_preference_work_together() {
        let mimes = vec![
            "text/html".to_string(),
            "text/plain".to_string(),
            "text/plain;charset=utf-8".to_string(),
            "IMAGE/PNG".to_string(),
        ];
        let (text_mime, has_png) = select_wayland_text_and_png_mimes(&mimes);
        assert_eq!(text_mime, Some("text/plain;charset=utf-8"));
        assert!(has_png);
        assert!(should_prefer_clipboard_image_over_text(Some(
            "https://example.com/pic.png"
        )));
        assert!(!should_prefer_clipboard_image_over_text(Some(
            "normal copied paragraph"
        )));

        let only_img = vec!["image/png".to_string()];
        assert_eq!(select_wayland_text_and_png_mimes(&only_img), (None, true));
        let only_text = vec!["TEXT/PLAIN;charset=utf-8".to_string()];
        assert_eq!(
            select_wayland_text_and_png_mimes(&only_text),
            (Some("TEXT/PLAIN;charset=utf-8"), false)
        );
    }

    #[test]
    fn classify_pipewire_video_buffer_rejects_corrupted_empty_zero_size_and_zero_damage() {
        const FULL_BYTES: usize = 1920 * 1080 * 4;
        assert_eq!(
            classify_pipewire_video_buffer(Some(0), 0, FULL_BYTES, false),
            Ok(())
        );
        assert_eq!(
            classify_pipewire_video_buffer(None, 0, FULL_BYTES, false),
            Ok(())
        );
        assert_eq!(
            classify_pipewire_video_buffer(
                Some(spa::sys::SPA_META_HEADER_FLAG_CORRUPTED),
                0,
                FULL_BYTES,
                false,
            ),
            Err(PipeWireVideoSkipReason::HeaderCorrupted)
        );
        assert_eq!(
            classify_pipewire_video_buffer(
                Some(0),
                spa::sys::SPA_CHUNK_FLAG_CORRUPTED as i32,
                0,
                false,
            ),
            Err(PipeWireVideoSkipReason::ChunkCorrupted)
        );
        assert_eq!(
            classify_pipewire_video_buffer(
                Some(0),
                spa::sys::SPA_CHUNK_FLAG_EMPTY as i32,
                FULL_BYTES,
                false,
            ),
            Err(PipeWireVideoSkipReason::ChunkEmpty)
        );
        assert_eq!(
            classify_pipewire_video_buffer(
                Some(0),
                (spa::sys::SPA_CHUNK_FLAG_CORRUPTED | spa::sys::SPA_CHUNK_FLAG_EMPTY) as i32,
                0,
                false,
            ),
            Err(PipeWireVideoSkipReason::ChunkCorrupted)
        );
        assert_eq!(
            classify_pipewire_video_buffer(Some(0), 0, 0, false),
            Err(PipeWireVideoSkipReason::ZeroChunkSize)
        );
        assert_eq!(
            classify_pipewire_video_buffer(Some(0), 0, FULL_BYTES, true),
            Err(PipeWireVideoSkipReason::ZeroDamage)
        );
    }

    #[test]
    fn select_latest_valid_video_buffer_keeps_valid_frame_and_preserves_pacer() {
        const FULL_BYTES: usize = 1920 * 1080 * 4;

        // Batch: valid frame followed by cursor-only corrupted zero-chunk buffer -> keeps valid frame.
        let mut slot: Option<u32> = None;
        assert_eq!(
            select_latest_valid_video_buffer(
                &mut slot,
                101,
                classify_pipewire_video_buffer(Some(0), 0, FULL_BYTES, false),
            ),
            None
        );
        assert_eq!(
            select_latest_valid_video_buffer(
                &mut slot,
                102,
                classify_pipewire_video_buffer(
                    Some(0),
                    spa::sys::SPA_CHUNK_FLAG_CORRUPTED as i32,
                    0,
                    false,
                ),
            ),
            Some(PipeWireVideoSkipReason::ChunkCorrupted)
        );
        assert_eq!(slot, Some(101));

        assert_eq!(
            select_latest_valid_video_buffer(
                &mut slot,
                103,
                classify_pipewire_video_buffer(Some(0), 0, FULL_BYTES, false),
            ),
            None
        );
        assert_eq!(slot, Some(103));

        // Batch containing only invalid/cursor-only buffers leaves `slot == None`
        // and does NOT advance `PipeWireFramePacer` so an immediately following valid frame emits.
        let base = Instant::now();
        let mut pacer = PipeWireFramePacer::new(60);
        assert!(pacer.should_emit(base));

        let mut cursor_only_slot: Option<u32> = None;
        for id in [201u32, 202u32] {
            let skipped = select_latest_valid_video_buffer(
                &mut cursor_only_slot,
                id,
                classify_pipewire_video_buffer(
                    Some(0),
                    spa::sys::SPA_CHUNK_FLAG_CORRUPTED as i32,
                    0,
                    false,
                ),
            );
            assert_eq!(skipped, Some(PipeWireVideoSkipReason::ChunkCorrupted));
        }
        assert_eq!(cursor_only_slot, None);
        // Because `cursor_only_slot` is `None`, `.process()` returns before touching `pacer`;
        // verify `pacer` still emits at the exact next 60 Hz due tick (base + 16.667 ms).
        assert!(pacer.should_emit(base + Duration::from_micros(16_667)));
    }

    #[test]
    fn meta_header_param_pod_serializes_cleanly() {
        let header_pod = build_meta_header_param_pod().expect("serialize SPA MetaHeader Pod");
        assert!(Pod::from_bytes(&header_pod).is_some());
        let (_, val) = spa::pod::deserialize::PodDeserializer::deserialize_any_from(&header_pod)
            .expect("deserialize SPA MetaHeader Pod");
        let spa::pod::Value::Object(obj) = val else {
            panic!("expected SPA Pod Object");
        };
        assert_eq!(obj.id, spa::param::ParamType::Meta.as_raw());
        let meta_type = obj
            .properties
            .iter()
            .find(|p| p.key == spa::sys::SPA_PARAM_META_type);
        assert!(matches!(
            meta_type.map(|p| &p.value),
            Some(spa::pod::Value::Id(id)) if id.0 == spa::sys::SPA_META_Header
        ));
    }

    #[test]
    fn cursor_pending_prevents_50ms_wait_and_wakes_blocked_next_frame() {
        let rt = WaylandRuntime::new_for_test(1, true);
        rt.cursor_metadata_active.store(true, Ordering::Release);
        let mut cap = WaylandPipeWireCapturer {
            runtime: Arc::clone(&rt),
            recovery_task: None,
            sleep_watcher_task: None,
        };

        // 1. Pre-notified case: cursor arrives while encoder is busy (no waiter in `next_frame` yet).
        {
            let mut g = rt.cursor_state.lock().unwrap();
            g.pending = Some(CursorUpdate {
                pos: Some((0.35, 0.70)),
                visible: true,
                shape: None,
            });
            rt.cursor_pending.store(true, Ordering::Release);
        }
        wake_for_cursor_update(&rt.latest);

        let t0 = Instant::now();
        let res = cap.next_frame().unwrap();
        let elapsed = t0.elapsed();
        assert!(res.is_none());
        assert!(
            elapsed < Duration::from_millis(5),
            "pre-notified cursor_pending should return immediately, took {elapsed:?}"
        );
        let taken = cap.take_cursor_update();
        assert!(taken.is_some());
        assert!(!rt.cursor_pending.load(Ordering::Acquire));

        // 2. Blocked-waiter case: `next_frame()` is already sleeping when cursor arrives.
        let rt_prod = Arc::clone(&rt);
        let producer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(5));
            {
                let mut g = rt_prod.cursor_state.lock().unwrap();
                g.pending = Some(CursorUpdate {
                    pos: Some((0.45, 0.70)),
                    visible: true,
                    shape: None,
                });
                rt_prod.cursor_pending.store(true, Ordering::Release);
            }
            wake_for_cursor_update(&rt_prod.latest);
        });

        let t1 = Instant::now();
        let res2 = cap.next_frame().unwrap();
        let elapsed2 = t1.elapsed();
        producer.join().unwrap();
        assert!(res2.is_none());
        assert!(
            elapsed2 < Duration::from_millis(30),
            "blocked next_frame() should wake on cursor update well under 30ms, took {elapsed2:?}"
        );
        let taken2 = cap.take_cursor_update();
        assert_eq!(taken2.and_then(|u| u.pos), Some((0.45, 0.70)));
        assert!(!rt.cursor_pending.load(Ordering::Acquire));
    }
