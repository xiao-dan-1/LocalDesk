use super::clipboard::ClipboardForwarder;
#[cfg(any(target_os = "linux", target_os = "windows"))]
use super::display::{needs_sdl_fallback, try_cuda_gl};
use super::display::{
    parse_viewer_render_pref, present_frame_timed, CachedOverlayOsd, ViewerRenderPref,
};
use super::input::ControlTx;
use super::session::{normalize_cursor_pos, supervise_session_lifecycle};
use super::*;
use crate::bulk::OutgoingPng;
use crate::decode_profile::Profile;
use crate::osd::OsdRenderer;
use anyhow::{anyhow, bail, Context, Result};
use localdesk_core::{CursorBitmap, LatencyReport, RawFrame, StageSummary, VideoDecoder};
use localdesk_media::{DecodedFrame, FfmpegH264Decoder};
use localdesk_proto::keymap::HID_KEY_RIGHT_CTRL;
use localdesk_proto::{
    unix_now_us, ChromaFormat, ControlMsg, FrameTimestamps, MonitorInfoMsg, PixelFormat, VideoCodec,
};
use localdesk_transport::{ConnectFailure, DisconnectKind, PairingRejectedError, QuicClient};
use sdl2::keyboard::{Keycode, Mod};
use sdl2::pixels::PixelFormatEnum;
use sdl2::rect::Rect;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

#[test]
fn probe_clock_does_not_publish_a_missing_or_mismatched_sample() {
    let counters = super::ViewerTelemetryCounters::default();
    assert_eq!(counters.probe_clock(), None);
    counters.probe_clock.lock().unwrap().record_pong(200, 410, 199);
    assert_eq!(counters.ping_min_rtt_ms(), None);
    counters.probe_clock.lock().unwrap().record_pong(200, 410, 220);
    counters.probe_clock.lock().unwrap().record_pong(250, 520, 300);
    assert_eq!(counters.probe_clock(), Some((200, 20)));
    assert_eq!(counters.ping_min_rtt_ms(), Some(0.020));
}

#[test]
fn clipboard_text_deduplicates_local_changes_and_remote_echoes() {
    let (tx, mut rx) = ControlTx::channel();
    let ctrl = ViewerUiShared::new(String::new(), String::new());
    assert!(ctrl.enter_connected(tx, String::new(), String::new(), None));
    let mut forwarder = ClipboardForwarder {
        last_local_clip: Some("initial".into()),
        ..Default::default()
    };
    forwarder.forward_local_text("initial".into(), &ctrl);
    forwarder.forward_local_text("local".into(), &ctrl);
    forwarder.forward_local_text("local".into(), &ctrl);
    assert_eq!(
        rx.try_recv().unwrap(),
        input::QueuedControl::Single(ControlMsg::ClipboardText("local".into()))
    );
    assert!(forwarder.text.accept_remote("remote").is_some());
    forwarder.forward_local_text("remote".into(), &ctrl);
    forwarder.forward_local_text(String::new(), &ctrl);
    assert!(rx.try_recv().is_err());
}

#[test]
fn clipboard_png_deduplicates_local_changes_and_remote_echoes() {
    let mut forwarder = ClipboardForwarder::default();
    let slot = OutgoingPng::default();
    let local = localdesk_proto::PNG_SIGNATURE.to_vec();
    let mut remote = local.clone();
    remote.push(1);
    forwarder.forward_local_png(local.clone(), &slot, None);
    assert_eq!(slot.take().as_ref(), Some(&local));
    forwarder.forward_local_png(local, &slot, None);
    assert!(forwarder.image.accept_remote(&remote));
    forwarder.forward_local_png(remote, &slot, Some("test"));
    forwarder.forward_local_png(vec![0], &slot, None);
    assert!(slot.take().is_none());
}

#[test]
fn render_preference_defaults_to_auto_and_respects_overrides() {
    use ViewerRenderPref::*;
    for val in [None, Some(""), Some("  "), Some("unknown"), Some(" Auto ")] {
        assert_eq!(parse_viewer_render_pref(val), Auto);
    }
    for val in ["sdl", " Canvas ", "SOFTWARE"] {
        assert_eq!(parse_viewer_render_pref(Some(val)), Sdl);
    }
    for val in [" CUDA_GL ", "cudagl", "gl", "OpenGL"] {
        assert_eq!(parse_viewer_render_pref(Some(val)), CudaGl);
    }
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
#[test]
fn desktop_first_decode_uses_pref_before_window_opens() {
    use ViewerRenderPref::*;
    for pref in [Sdl, CudaGl, Auto] {
        let mut shared = ViewerUiShared::new(String::new(), String::new());
        // Headless returns before desktop preparation.
        assert!(!shared.prefer_cuda_zero_copy.load(Ordering::Acquire));
        shared.prepare_desktop(pref);
        let worker = Arc::clone(&shared.prefer_cuda_zero_copy);
        assert_eq!(worker.load(Ordering::Acquire), pref != Sdl);
        shared.display_opened(pref != Sdl);
        assert_eq!(worker.load(Ordering::Acquire), pref != Sdl);
    }
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
#[test]
fn busy_ring_retries_last_frame_without_displacing_a_newer_one() -> Result<()> {
    use localdesk_core::{ScreenCapturer, SyntheticCapturer};
    let latest = ViewerLatest::new();
    let mut cap = SyntheticCapturer::new(16, 16);
    let mut next = || -> Result<ViewerFrame> {
        Ok((DecodedFrame::Cpu(cap.next_frame()?.unwrap()), FrameTimestamps::default(), 0, None))
    };
    let first = next()?;
    assert!(latest.defer_if_latest(0, first)?);
    let pending = latest.take_frame()?.unwrap();
    let newer = next()?;
    let seq = newer.0.seq();
    assert!(latest.push(newer).is_none());
    assert!(!latest.defer_if_latest(0, pending)?);
    assert_eq!(latest.take_frame()?.unwrap().0.seq(), seq);
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
#[test]
fn desktop_fallback_cannot_be_undone_by_late_window_init() {
    let mut shared = ViewerUiShared::new(String::new(), String::new());
    shared.prepare_desktop(ViewerRenderPref::CudaGl);
    let worker = Arc::clone(&shared.prefer_cuda_zero_copy);
    worker.store(false, Ordering::Release); // unsupported first surface
    shared.display_opened(true);
    assert!(needs_sdl_fallback(&worker, || panic!("interop re-enabled")));
    assert!(!worker.load(Ordering::Acquire));
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
#[test]
fn desktop_open_failure_recovers_in_flight_frame_for_sdl() -> Result<()> {
    use localdesk_core::{ScreenCapturer, SyntheticCapturer, VideoEncoder};
    use localdesk_media::{EncoderConfig, EncoderPreference, FfmpegH264Encoder};
    const CHILD: &str = "LOCALDESK_TEST_GL_OPEN_FAILURE";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe()?)
            .arg("desktop_open_failure_recovers_in_flight_frame_for_sdl")
            .env(CHILD, "1")
            .env("SDL_VIDEODRIVER", "dummy")
            .status()?;
        assert!(status.success());
        return Ok(());
    }
    let mut shared = ViewerUiShared::new(String::new(), String::new());
    let pref = ViewerRenderPref::CudaGl;
    shared.prepare_desktop(pref);
    let worker = Arc::clone(&shared.prefer_cuda_zero_copy);
    let mut cap = SyntheticCapturer::new(320, 192);
    let mut enc = FfmpegH264Encoder::new(EncoderConfig {
        allow_intra_refresh: true,
        width: 320,
        height: 192,
        fps: 60,
        bitrate_kbps: 1200,
        preference: EncoderPreference::X264,
        chroma: ChromaFormat::Yuv420,
    })?;
    let mut decoder = FfmpegH264Decoder::new_for_codec(enc.codec())?;
    let packet = enc.encode(&cap.next_frame()?.unwrap(), true)?;
    let (mut frame, _) =
        decoder.decode_frame_with_timestamps(&packet, worker.load(Ordering::Acquire))?;
    eprintln!("in-flight fallback decoder={}", decoder.name());
    if decoder.name() == "h264-cuda" {
        assert!(matches!(frame, DecodedFrame::Cuda(_)));
    }
    let seq = frame.seq();
    let gl = try_cuda_gl::<()>(pref, || bail!("driver unavailable"));
    shared.display_opened(gl.is_some());
    assert!(!worker.load(Ordering::Acquire));
    let sdl = sdl2::init().map_err(anyhow::Error::msg)?;
    let video = sdl.video().map_err(anyhow::Error::msg)?;
    let canvas = video
        .window("fallback", 320, 192)
        .hidden()
        .build()?
        .into_canvas()
        .software()
        .build()?;
    let mut display = ViewerDisplay::Sdl(canvas);
    let switched = display.present_gl_or_fallback(&mut frame, &worker, |_, _| {
        panic!("SDL must not attempt CUDA interop")
    })?;
    assert!(switched.is_none());
    assert!(matches!(frame, DecodedFrame::Cpu(_)));
    assert_eq!(frame.seq(), seq);
    let next = enc.encode(&cap.next_frame()?.unwrap(), false)?;
    let (frame, _) =
        decoder.decode_frame_with_timestamps(&next, worker.load(Ordering::Acquire))?;
    assert!(matches!(frame, DecodedFrame::Cpu(_)));
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
#[test]
fn gl_fallback_handles_missing_driver_and_runtime_failure_once() {
    use ViewerRenderPref::*;
    assert_eq!(try_cuda_gl::<()>(Sdl, || panic!("SDL must not load CUDA")), None);
    assert_eq!(try_cuda_gl::<()>(CudaGl, || bail!("driver unavailable")), None);
    assert_eq!(try_cuda_gl::<()>(Auto, || bail!("non-NVIDIA context")), None);
    assert_eq!(try_cuda_gl(Auto, || Ok(42)), Some(42));
    let prefer = AtomicBool::new(true);
    assert!(!needs_sdl_fallback(&prefer, || Ok(())));
    assert!(needs_sdl_fallback(&prefer, || bail!("register failed")));
    assert!(!prefer.load(Ordering::Acquire));
    assert!(needs_sdl_fallback(&prefer, || panic!("disabled interop retried")));
}

// Use child-only environment overrides: other tests run concurrently and
// must never see a changed SDL driver or a shared diagnostic destination.
#[test]
fn decode_profile_switch_overwrite_sdl_and_drop() -> Result<()> {
    use localdesk_core::{ScreenCapturer, SyntheticCapturer, VideoEncoder};
    use localdesk_media::{EncoderConfig, EncoderPreference, FfmpegH264Encoder};
    const CHILD: &str = "LOCALDESK_TEST_PROFILE_CHILD";
    const KEY: &str = "LOCALDESK_DECODE_PROFILE";
    let Some(mode) = std::env::var_os(CHILD) else {
        let dir = std::env::temp_dir().join(format!("ld-profile-{}-{}", std::process::id(), unix_now_us()));
        std::fs::create_dir(&dir)?;
        for mode in ["unset", "empty", "enabled"] {
            let mut cmd = std::process::Command::new(std::env::current_exe()?);
            cmd.current_dir(&dir)
                .args(["--exact", "viewer::tests::decode_profile_switch_overwrite_sdl_and_drop"])
                .env(CHILD, mode)
                .env("SDL_VIDEODRIVER", "dummy")
                .env("CUDA_VISIBLE_DEVICES", "-1")
                .env_remove(KEY);
            if mode != "unset" {
                cmd.env(KEY, if mode == "empty" { "" } else { "frames.jsonl" });
            }
            let child = cmd.output()?;
            assert!(child.status.success(), "{}\n{}", String::from_utf8_lossy(&child.stdout),
                String::from_utf8_lossy(&child.stderr));
            if mode != "enabled" {
                assert_eq!(std::fs::read_dir(&dir)?.count(), 0);
            }
        }
        std::fs::remove_file(dir.join("frames.jsonl"))?;
        std::fs::remove_dir(dir)?;
        return Ok(());
    };

    let profile = Profile::from_env()?;
    let mut cap = SyntheticCapturer::new(320, 192);
    let mut enc = FfmpegH264Encoder::new(EncoderConfig {
        allow_intra_refresh: true,
        width: 320, height: 192, fps: 60, bitrate_kbps: 1200,
        preference: EncoderPreference::X264, chroma: ChromaFormat::Yuv444,
    })?;
    let mut decoder = FfmpegH264Decoder::new()?;
    let latest = ViewerLatest::new();
    for seq in 0..2 {
        let mut packet = enc.encode(&cap.next_frame()?.unwrap(), true)?;
        packet.header.seq = seq;
        packet.header.timestamps.recv_us = 100;
        let mut sample = profile.start(&packet);
        assert_eq!(sample.is_some(), mode == "enabled");
        let (frame, ts) = decoder.decode_frame_with_profile(
            &packet, false, sample.as_mut().map(|p| p.decode()),
        )?;
        if let Some(p) = &mut sample {
            p.decoded(112, frame.width(), frame.height());
        }
        drop(latest.push((frame, ts, 112, sample)));
    }
    let (frame, mut ts, _, mut sample) = latest.take_frame()?.unwrap();
    assert_eq!(frame.seq(), 1);
    if mode != "enabled" {
        return Ok(());
    }
    let raw = match frame {
        DecodedFrame::Cpu(raw) => raw,
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        DecodedFrame::Cuda(_) => bail!("CPU frame required"),
    };
    let sdl = sdl2::init().map_err(anyhow::Error::msg)?;
    let video = sdl.video().map_err(anyhow::Error::msg)?;
    let mut canvas = video.window("probe", 320, 192).hidden().build()?
        .into_canvas().software().build()?;
    let creator = canvas.texture_creator();
    let mut texture = creator.create_texture_streaming(PixelFormatEnum::BGRA32, 16, 16)?;
    let (mut w, mut h, mut fmt) = (16, 16, PixelFormat::Bgra);
    let p = sample.as_mut().unwrap();
    p.take_for_ui();
    let mut target = SdlTexTarget {
        creator: &creator,
        texture: &mut texture,
        tex_w: &mut w,
        tex_h: &mut h,
        tex_format: &mut fmt,
    };
    assert!(present_frame_timed(&mut canvas, &mut target, &raw, None, None, Some(p.render()))?);
    ts.present_us = 230;
    p.consumed(canvas.info().name, ts);
    drop(profile);
    drop(sample); // last owner must drain both rows, even below buffer capacity
    let data = std::fs::read_to_string("frames.jsonl")?;
    assert!(data.ends_with('\n'));
    let rows: Vec<serde_json::Value> = data.lines().map(serde_json::from_str)
        .collect::<serde_json::Result<_>>()?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["frame_seq"], 0);
    assert_eq!(rows[0]["overwritten_before_present"], true);
    assert!(rows[0]["recv_to_present_us"].is_null());
    let row = &rows[1];
    assert_eq!(row["source"], "decode");
    assert_eq!(row["outcome"], "presented");
    assert_eq!(row["frame_seq"], 1);
    assert_eq!(row["overwritten_before_present"], false);
    assert_eq!(row["render_driver"], "software");
    assert_eq!(row["decode_queue_us"], 12);
    assert_eq!(row["recv_to_present_us"], 130);
    assert!(matches!(row["convert_branch"].as_str(), Some("yuv444_avx2" | "yuv444_scalar")));
    for k in ["packet_prepare_us", "decode_submit_receive_us", "hw_download_us",
              "hw_download_retries", "cpu_convert_us", "decode_total_us", "ui_wait_us",
              "texture_recreate_us", "texture_update_us", "draw_present_us", "payload_bytes",
              "map_us", "copy_us", "unmap_us", "fence_wait_us", "draw_surface_us",
              "fence_create_us", "draw_us", "swap_us", "busy_retries"] {
        assert!(row[k].is_u64(), "{k}");
    }
    Ok(())
}

#[test]
fn scancode_discriminants_match_usb_hid() {
    use localdesk_proto::keymap::{HID_KEY_LEFT_GUI, HID_KEY_RIGHT_GUI};
    use sdl2::keyboard::Scancode;
    assert_eq!(Scancode::A as i32 as u32, 0x04);
    assert_eq!(Scancode::LCtrl as i32 as u32, 0xE0);
    assert_eq!(Scancode::RCtrl as i32 as u32, HID_KEY_RIGHT_CTRL);
    assert_eq!(Scancode::LGui as i32 as u32, HID_KEY_LEFT_GUI);
    assert_eq!(Scancode::RGui as i32 as u32, HID_KEY_RIGHT_GUI);
}

#[test]
fn sdl_key_forwarding_enforces_mode_isolation_and_hook_dedup() {
    use localdesk_proto::keymap::{HID_KEY_L, HID_KEY_LEFT_GUI, HID_KEY_RIGHT_GUI};

    // Non-Grab mode: Win/Super must stay local and never leak to remote; regular keys pass.
    assert!(!should_forward_sdl_key(false, false, HID_KEY_LEFT_GUI));
    assert!(!should_forward_sdl_key(false, false, HID_KEY_RIGHT_GUI));
    assert!(should_forward_sdl_key(false, false, HID_KEY_L));

    // Grab mode without Windows native hook (e.g. Linux): SDL forwards Super.
    assert!(should_forward_sdl_key(true, false, HID_KEY_LEFT_GUI));
    assert!(should_forward_sdl_key(true, false, HID_KEY_RIGHT_GUI));
    assert!(should_forward_sdl_key(true, false, HID_KEY_L));

    // Grab mode with active Windows WH_KEYBOARD_LL hook: hook forwards Super, SDL deduplicates.
    assert!(!should_forward_sdl_key(true, true, HID_KEY_LEFT_GUI));
    assert!(!should_forward_sdl_key(true, true, HID_KEY_RIGHT_GUI));
    assert!(should_forward_sdl_key(true, true, HID_KEY_L));
}

#[test]
fn viewer_title_highlights_grab_state_immediately_even_without_stats() {
    let base = ViewerTitleParams {
        host_name: "msi",
        stream_w: 1920,
        stream_h: 1080,
        encoder_label: "h264_nvenc",
        one_to_one: false,
        fullscreen: false,
        enable_input: true,
        grabbed: false,
        host_locked: false,
        input_blocked: false,
        reconnect_banner: None,
        monitor_badge: None,
        report: None,
    };
    let non_grab = format_viewer_title(&base);
    assert!(non_grab.contains("2xRCtrl=Grab"));
    assert!(non_grab.contains("Win=Local"));
    assert!(!non_grab.starts_with("[GRABBED"));

    let grabbed = format_viewer_title(&ViewerTitleParams {
        grabbed: true,
        ..base
    });
    assert!(grabbed.starts_with("[GRABBED | 2xRCtrl=Release]"));
    assert!(grabbed.contains("msi (1920x1080)"));

    let locked = format_viewer_title(&ViewerTitleParams {
        host_locked: true,
        ..base
    });
    assert!(locked.starts_with("[HOST LOCKED | run: localdesk unlock]"));
    assert!(locked.contains("msi (1920x1080)"));

    let stats = LatencyReport {
        sample_count: 30,
        fps: 60.0,
        encode: StageSummary { p50_ms: 4.1, p95_ms: 6.2, p99_ms: 7.0 },
        net: StageSummary { p50_ms: 0.4, p95_ms: 0.8, p99_ms: 1.0 },
        decode: StageSummary { p50_ms: 2.0, p95_ms: 3.1, p99_ms: 3.5 },
        decode_queue: StageSummary::default(),
        decode_exec: StageSummary { p50_ms: 2.0, p95_ms: 3.1, p99_ms: 3.5 },
        present: StageSummary { p50_ms: 0.2, p95_ms: 0.4, p99_ms: 0.5 },
        total: StageSummary { p50_ms: 7.0, p95_ms: 10.5, p99_ms: 11.2 },
        jitter: StageSummary { p50_ms: 0.5, p95_ms: 1.2, p99_ms: 1.5 },
        active_jitter: Some(StageSummary { p50_ms: 0.5, p95_ms: 1.2, p99_ms: 1.5 }),
        active_jitter_samples: 28,
        transit_jitter: Some(StageSummary::default()),
    };
    let grabbed_with_stats = format_viewer_title(&ViewerTitleParams {
        one_to_one: true,
        grabbed: true,
        report: Some(&stats),
        ..base
    });
    assert!(grabbed_with_stats.starts_with("[GRABBED | 2xRCtrl=Release]"));
    assert!(grabbed_with_stats.contains("60.0 fps"));
    assert!(grabbed_with_stats.contains("[h264_nvenc 1:1]"));
}

#[test]
fn local_cursor_hide_policy_enforces_viewport_focus_lock_and_active_bounds() {
    // Hide local OS cursor only when controlling, inside viewport, focused, unlocked,
    // and out-of-band remote cursor state is active.
    assert!(should_hide_local_cursor(true, true, true, false, true));
    // View-only (--no-input): always keep local OS cursor visible.
    assert!(!should_hide_local_cursor(false, true, true, false, true));
    // Letterbox / outside window.
    assert!(!should_hide_local_cursor(true, false, true, false, true));
    // Unfocused window.
    assert!(!should_hide_local_cursor(true, true, false, false, true));
    // Host locked overlay.
    assert!(!should_hide_local_cursor(true, true, true, true, true));
    // Host does not have active out-of-band cursor (e.g., Embedded fallback).
    assert!(!should_hide_local_cursor(true, true, true, false, false));
}

#[test]
fn bug4_sdl_hints_have_no_redundant_hint_prefix_and_focus_gained_stops_ime() {
    for &(key, _val) in viewer_sdl_hints() {
        assert!(key.starts_with("SDL_"));
        assert!(
            !key.starts_with("SDL_HINT_"),
            "rust-sdl2 expects raw SDL_* hint names without SDL_HINT_ prefix: {key}"
        );
    }
    assert!(should_stop_text_input(true));
    assert!(!should_stop_text_input(false));
}

#[test]
fn bug5_viewer_redraw_state_triggers_present_without_new_frame() {
    let mut st = ViewerRedrawState::default();
    assert!(st.should_wait_for_frame(false));
    st.request_redraw();
    // Exposed / Resized / cursor dirty wakes main loop even with no new video frame.
    assert!(!st.should_wait_for_frame(false));
    assert!(st.take_redraw());
    assert!(!st.take_redraw());
    st.request_redraw();
    st.on_frame_presented();
    assert!(st.should_wait_for_frame(false));
}


#[test]
fn stale_osd_refresh_never_forces_sdl_loop_to_spin() {
    // Right-Ctrl grab toggles set osd_force_refresh even with --osd off; the
    // SDL loop must still wait for events instead of re-rendering forever.
    assert!(!viewer_needs_immediate_iteration(false, true, false, false));
    // Paused streams skip OSD rendering, so the flag must not bypass waiting.
    assert!(!viewer_needs_immediate_iteration(false, true, true, true));
    // Active OSD refresh still takes one immediate iteration.
    assert!(viewer_needs_immediate_iteration(false, true, true, false));
    assert!(viewer_needs_immediate_iteration(true, false, false, true));
}

#[test]
fn counterexamples_cursor_pos_nan_rejected_and_bitmap_arc_zero_copy() {
    assert_eq!(normalize_cursor_pos(f32::NAN, 0.5), None);
    assert_eq!(normalize_cursor_pos(0.5, f32::NEG_INFINITY), None);
    assert_eq!(normalize_cursor_pos(-0.5, 1.5), Some((0.0, 1.0)));

    let bmp = Arc::new(CursorBitmap {
        shape_hash: 42,
        width: 64,
        height: 64,
        hotspot_x: 0,
        hotspot_y: 0,
        rgba: vec![255u8; 64 * 64 * 4],
    });
    let mut st = RemoteCursorState {
        active: true,
        visible: true,
        pos: Some((0.5, 0.5)),
        pos_version: 0,
        shape: Some(Arc::clone(&bmp)),
        shape_version: 1,
        dirty: true,
    };
    let (snap1, dirty1) = st.snapshot_and_clear_dirty();
    assert!(dirty1);
    let (snap2, dirty2) = st.snapshot_and_clear_dirty();
    assert!(!dirty2);
    assert!(Arc::ptr_eq(snap1.shape.as_ref().unwrap(), &bmp));
    assert!(Arc::ptr_eq(snap2.shape.as_ref().unwrap(), &bmp));
}

#[test]
fn reconnect_policy_exponential_backoff_caps_and_resets() {
    let mut policy =
        ReconnectPolicy::new(Duration::from_millis(500), Duration::from_millis(5000));
    assert_eq!(policy.next_delay(), (1, Duration::from_millis(500)));
    assert_eq!(policy.next_delay(), (2, Duration::from_millis(1000)));
    assert_eq!(policy.next_delay(), (3, Duration::from_millis(2000)));
    assert_eq!(policy.next_delay(), (4, Duration::from_millis(4000)));
    assert_eq!(policy.next_delay(), (5, Duration::from_millis(5000)));
    assert_eq!(policy.next_delay(), (6, Duration::from_millis(5000)));
    policy.reset();
    assert_eq!(policy.next_delay(), (1, Duration::from_millis(500)));
}

#[tokio::test]
async fn local_configuration_errors_are_terminal_before_connecting() {
    let addr = "127.0.0.1:0".parse().unwrap();
    for (fp, tofu) in [(None, false), (None, true), (Some("invalid"), false)] {
        let err = connect_client_session(addr, fp, None, None, tofu, false, "test")
            .await
            .err()
            .expect("missing local pairing data");
        assert!(err.is::<ViewerConfigError>());
        assert!(is_non_retryable_connect_error(&err));
    }
}

#[test]
fn non_retryable_connect_errors_detected() {
    let addr = "127.0.0.1:0".parse().unwrap();
    for err in [
        anyhow::Error::new(PairingRejectedError {
            reason: "changed message".into(),
        }),
        ConnectFailure::Certificate.into(),
        ConnectFailure::Fingerprint.into(),
        ConnectFailure::Protocol.into(),
        ViewerConfigError::MissingToken(addr).into(),
        ViewerConfigError::UnknownHost("alias".into()).into(),
        ViewerConfigError::FingerprintConflict(addr).into(),
        ViewerConfigError::InvalidAlias.into(),
        ViewerConfigError::InvalidTarget.into(),
    ] {
        assert!(is_non_retryable_connect_error(
            &err.context("viewer reconnect")
        ));
    }
    for kind in [ConnectFailure::Timeout, ConnectFailure::Transport] {
        let err = anyhow!("certificate: unknown host, fingerprint").context(kind);
        assert!(!is_non_retryable_connect_error(&err));
    }
    assert!(!is_non_retryable_connect_error(&anyhow!(
        "connection refused: certificate, unknown host"
    )));
}

#[test]
fn viewer_title_shows_reconnecting_banner() {
    let title = format_viewer_title(&ViewerTitleParams {
        host_name: "msi",
        stream_w: 1920,
        stream_h: 1080,
        encoder_label: "hevc_nvenc 4:4:4",
        one_to_one: false,
        fullscreen: false,
        enable_input: true,
        grabbed: true,
        host_locked: true,
        input_blocked: true,
        reconnect_banner: Some("RECONNECTING #2 (1.0s)"),
        monitor_badge: None,
        report: None,
    });
    assert!(title.starts_with("[RECONNECTING #2 (1.0s) | Esc=Quit]"));
    assert!(title.contains("msi (1920x1080)"));
}

enum ReadFault {
    Hold(usize),
    HoldLast,
    TruncateLast,
}

async fn check_recovery_idr(
    key: usize,
    fault: ReadFault,
    expected_plis: usize,
) -> Result<()> {
    use localdesk_core::{ScreenCapturer, SyntheticCapturer, VideoEncoder};
    use localdesk_media::{EncoderConfig, EncoderPreference, FfmpegH264Encoder};
    use localdesk_proto::encode_video_header_fixed;
    use localdesk_transport::{HostIdentity, HostInfo, QuicHost};

    let mut capture = SyntheticCapturer::new(320, 192);
    let mut encoder = FfmpegH264Encoder::new(EncoderConfig {
        allow_intra_refresh: true,
        width: 320,
        height: 192,
        fps: 60,
        bitrate_kbps: 1_200,
        preference: EncoderPreference::X264,
        chroma: ChromaFormat::Yuv420,
    })?;
    let mut packets = Vec::new();
    for seq in 0..=key {
        let mut frame = capture.next_frame()?.unwrap();
        frame.seq = seq as u64;
        let packet = encoder.encode(&frame, seq == key)?;
        assert_eq!(packet.header.is_keyframe, seq == 0 || seq == key);
        packets.push(packet);
    }

    let id = HostIdentity::generate()?;
    let host = QuicHost::bind(
        "127.0.0.1:0".parse()?,
        id.clone(),
        HostInfo {
            host_name: "reorder-test".into(),
            width: 320,
            height: 192,
            codec: VideoCodec::H264,
            encoder_name: "libx264".into(),
            chroma: ChromaFormat::Yuv420,
        },
    )?;
    let addr = host.local_addr()?;
    let (mut server, (client, welcome)) = tokio::try_join!(
        host.accept(),
        QuicClient::connect(addr, &id.fingerprint_sha256, &id.pairing_token, "viewer-test"),
    )?;
    let info = parse_welcome_info(welcome, "libx264")?;
    let shared = Arc::new(ViewerUiShared::new(info.host_name.clone(), info.encoder_label.clone()));
    let workers =
        spawn_session_workers(client, &info, FfmpegH264Decoder::new()?, addr, &shared, WorkerMode::Standalone);
    let next_seq = || async {
        loop {
            if let Some((frame, _, _, _)) = shared.latest.take_frame()? {
                return Ok::<_, anyhow::Error>(frame.seq());
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    };
    let result = tokio::time::timeout(Duration::from_secs(3), async {
        server.video.send_video_frame(&packets[0]).await?;
        anyhow::ensure!(next_seq().await? == 0, "missing initial IDR");
        // A delayed payload can still complete. A short FIN must cause a PLI
        // even if no later stream arrives to expose the gap.
        let mut requests = Vec::new();
        let mut held = Vec::new();
        for (i, pkt) in packets[1..key].iter().enumerate() {
            let last = matches!(fault, ReadFault::TruncateLast | ReadFault::HoldLast) && i + 2 == key;
            if last || matches!(fault, ReadFault::Hold(n) if i < n) {
                let mut stream = server.conn.open_uni().await?;
                stream.write_all(&encode_video_header_fixed(&pkt.header)).await?;
                stream.write_all(&pkt.payload[..pkt.payload.len() - 1]).await?;
                if matches!(fault, ReadFault::TruncateLast) {
                    stream.finish()?;
                } else {
                    held.push(stream);
                }
                if last {
                    loop {
                        if let ControlMsg::RequestKeyframe { reason } = server.control_rx.recv_control().await? {
                            requests.push(reason);
                            break;
                        }
                    }
                }
            } else {
                server.video.send_video_frame(pkt).await?;
            }
        }
        server.video.send_video_frame(&packets[key]).await?;
        while next_seq().await? != key as u64 {
            anyhow::ensure!(matches!(fault, ReadFault::Hold(0)), "dependent frame escaped the gap");
        }
        // A marker on the same ordered control channel fences all earlier requests.
        workers.ctrl_out_tx.send(ControlMsg::Ping { client_us: 0 })?;
        loop {
            match server.control_rx.recv_control().await? {
                ControlMsg::RequestKeyframe { reason } => requests.push(reason),
                ControlMsg::Ping { client_us: 0 } => break,
                _ => {}
            }
        }
        anyhow::ensure!(requests.len() == expected_plis, "unexpected PLIs: {requests:?}");
        let counters = workers.telemetry_counters.snapshot();
        anyhow::ensure!(counters.decode_errors == 0);
        anyhow::ensure!(matches!(fault, ReadFault::Hold(0)) || counters.frames_received == 2);
        anyhow::ensure!(
            counters.frames_received + counters.seq_gap_dropped == key as u64 + 1,
            "received {}, skipped {}",
            counters.frames_received,
            counters.seq_gap_dropped
        );
        Ok::<_, anyhow::Error>(())
    })
    .await;
    workers.abort_and_close(b"reorder test done").await;
    result.context("recovery IDR never reached the viewer")?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovery_idr_counts_superseded_frames_once_in_a_complete_burst() -> Result<()> {
    check_recovery_idr(4, ReadFault::Hold(0), 0).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn truncated_last_stream_recovers_during_idle() -> Result<()> {
    check_recovery_idr(2, ReadFault::TruncateLast, 1).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unfinished_last_stream_recovers_without_a_following_frame_or_fin() -> Result<()> {
    check_recovery_idr(2, ReadFault::HoldLast, 1).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovery_idr_passes_a_gap_with_two_pending_frames() -> Result<()> {
    check_recovery_idr(4, ReadFault::Hold(1), 0).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovery_idr_passes_three_incomplete_streams() -> Result<()> {
    check_recovery_idr(4, ReadFault::Hold(3), 0).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovery_idr_passes_a_full_reorder_window() -> Result<()> {
    check_recovery_idr(10, ReadFault::Hold(1), 0).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovery_idr_after_all_readers_stall_needs_one_request() -> Result<()> {
    check_recovery_idr(5, ReadFault::Hold(4), 1).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn supervise_viewer_reconnects_on_host_restart_and_stops_on_takeover_or_auth_reject() {
    use localdesk_core::{RawFrame, VideoEncoder};
    use localdesk_media::{EncoderConfig, EncoderPreference, FfmpegH264Encoder};
    use localdesk_transport::{
        HostIdentity, HostInfo, QuicHost, CLOSE_CODE_EVICTED_TAKEOVER, CLOSE_CODE_NORMAL,
    };
    use std::net::{IpAddr, Ipv4Addr};

    let mut enc = FfmpegH264Encoder::new(EncoderConfig {
        allow_intra_refresh: true,
        width: 320,
        height: 240,
        fps: 60,
        bitrate_kbps: 1500,
        preference: EncoderPreference::X264,
        chroma: ChromaFormat::Yuv420,
    })
    .expect("x264 test encoder");
    let mut idr_raw = RawFrame {
        seq: 0,
        width: 320,
        height: 240,
        stride: 320 * 4,
        format: PixelFormat::Bgra,
        data: vec![32u8; 320 * 240 * 4],
        dirty_rects: Vec::new(),
        capture_us: unix_now_us(),
    };
    let pkt0 = enc.encode(&idr_raw, true).expect("encode idr");
    idr_raw.seq = 101;
    idr_raw.capture_us = unix_now_us();
    idr_raw.data.fill(224);
    let pkt1 = enc.encode(&idr_raw, true).expect("encode restart IDR");
    assert!(localdesk_media::annex_b_has_idr(&pkt0));
    assert!(localdesk_media::annex_b_has_idr(&pkt1));

    async fn expect_frame(latest: &ViewerLatest, seq: u64, gray: u8) {
        let frame = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some((frame, ..)) = latest.take_frame().expect("take frame") {
                    break frame;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("expected decoded frame");
        assert_eq!((frame.width(), frame.height(), frame.seq()), (320, 240, seq));
        let DecodedFrame::Cpu(raw) = frame else { panic!("expected CPU output") };
        let bgra = localdesk_media::raw_frame_to_bgra(&raw).expect("convert decoded pixels");
        let center = (120 * 320 + 160) * 4;
        let rgb = &bgra[center..center + 3];
        assert!(rgb.iter().all(|v| v.abs_diff(gray) <= 8), "seq={seq}, pixels={rgb:?}");
    }

    // Part A: Recoverable host restart auto-reconnects and restores video + control.
    let id_a = HostIdentity::generate().expect("identity A");
    let fp_a = id_a.fingerprint_sha256.clone();
    let tok_a = id_a.pairing_token.clone();
    let info_a = HostInfo {
        host_name: "restart-host".to_string(),
        width: 320,
        height: 240,
        codec: VideoCodec::H264,
        encoder_name: "libx264".to_string(),
        chroma: ChromaFormat::Yuv420,
    };
    let host1 = QuicHost::bind(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        id_a.clone(),
        info_a.clone(),
    )
    .expect("bind host1");
    let addr_a = host1.local_addr().expect("addr_a");

    let (consumed, first_delivered) = tokio::sync::oneshot::channel();
    let host_task_a = tokio::spawn(async move {
        let s1 = host1.accept().await.expect("accept s1");
        s1.video.send_video_frame(&pkt0).await.expect("send pkt0");
        first_delivered.await.expect("first frame was not consumed");
        s1.handle().close(CLOSE_CODE_NORMAL, b"host shutting down");
        drop(s1);
        host1.close();
        drop(host1);
        tokio::time::sleep(Duration::from_millis(120)).await;

        let host2 = loop {
            match QuicHost::bind(addr_a, id_a.clone(), info_a.clone()) {
                Ok(h) => break h,
                Err(_) => tokio::time::sleep(Duration::from_millis(40)).await,
            }
        };
        let s2 = host2.accept().await.expect("accept reconnected s2");
        s2.video.send_video_frame(&pkt1).await.expect("send pkt1");
        (s2, host2)
    });

    let (sess_a, wel_a) = connect_client_session(
        addr_a,
        Some(&fp_a),
        Some(&tok_a),
        None,
        false,
        false,
        "test-viewer",
    )
    .await
    .expect("initial connect A");
    let parsed_a = parse_welcome_info(wel_a, "libx264").expect("welcome A");
    let dec_a = FfmpegH264Decoder::new_for_codec(parsed_a.host_codec).expect("dec A");
    let shared_a = Arc::new(ViewerUiShared::new(
        parsed_a.host_name.clone(),
        parsed_a.encoder_label.clone(),
    ));
    let (ui_tx_a, ui_rx_a) = tokio::sync::watch::channel(false);
    let (ev_tx_a, mut ev_rx_a) = mpsc::unbounded_channel();
    let opts_a = ViewerOptions {
        match_resolution: false,
        addr: addr_a,
        fingerprint: Some(fp_a.clone()),
        token: Some(tok_a.clone()),
        alias: None,
        tofu: false,
        persist_known_host: false,
        headless_frames: None,
        encoder_label: "libx264".to_string(),
        enable_input: true,
        auto_reconnect: true,
        fullscreen: false,
        osd: false,
    };
    let sup_a = tokio::spawn(supervise_session_lifecycle(
        opts_a,
        (sess_a, parsed_a, dec_a),
        Arc::clone(&shared_a),
        ui_rx_a,
        "test",
        ReconnectPolicy::new(Duration::from_millis(60), Duration::from_millis(200)),
        Some(ev_tx_a),
    ));

    expect_frame(&shared_a.latest, 0, 32).await;
    consumed.send(()).expect("signal first frame consumed");
    let mut events_a = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(ev)) =
            tokio::time::timeout(Duration::from_millis(500), ev_rx_a.recv()).await
        {
            events_a.push(ev.clone());
            if matches!(ev, SupervisorEvent::Connected(2)) {
                break;
            }
        }
    }
    assert!(
        events_a.contains(&SupervisorEvent::Reconnecting(1)),
        "expected reconnect attempt, got {events_a:?}"
    );
    assert!(
        events_a.contains(&SupervisorEvent::Connected(2)),
        "expected reconnected session 2, got {events_a:?}"
    );
    expect_frame(&shared_a.latest, 101, 224).await;

    shared_a.mark_closed();
    let _ = ui_tx_a.send(true);
    let _ = sup_a.await;
    let (_s2, host2) = host_task_a.await.expect("host_task_a");
    host2.close();

    // Part B: Takeover eviction stops immediately with 0 reconnect attempts.
    let id_b = HostIdentity::generate().expect("identity B");
    let fp_b = id_b.fingerprint_sha256.clone();
    let tok_b = id_b.pairing_token.clone();
    let host_b = QuicHost::bind(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        id_b,
        HostInfo {
            host_name: "takeover-host".to_string(),
            width: 320,
            height: 240,
            codec: VideoCodec::H264,
            encoder_name: "libx264".to_string(),
            chroma: ChromaFormat::Yuv420,
        },
    )
    .expect("bind host_b");
    let addr_b = host_b.local_addr().expect("addr_b");
    let host_task_b = tokio::spawn(async move {
        let s1 = host_b.accept().await.expect("accept b");
        tokio::time::sleep(Duration::from_millis(50)).await;
        s1.handle()
            .close(CLOSE_CODE_EVICTED_TAKEOVER, b"replaced by new viewer session");
        tokio::time::sleep(Duration::from_millis(50)).await;
        host_b
    });
    let (sess_b, wel_b) = connect_client_session(
        addr_b,
        Some(&fp_b),
        Some(&tok_b),
        None,
        false,
        false,
        "evict-v",
    )
    .await
    .expect("connect B");
    let parsed_b = parse_welcome_info(wel_b, "libx264").expect("welcome B");
    let dec_b = FfmpegH264Decoder::new_for_codec(parsed_b.host_codec).expect("dec B");
    let shared_b = Arc::new(ViewerUiShared::new(
        parsed_b.host_name.clone(),
        parsed_b.encoder_label.clone(),
    ));
    let (_ui_tx_b, ui_rx_b) = tokio::sync::watch::channel(false);
    let (ev_tx_b, mut ev_rx_b) = mpsc::unbounded_channel();
    let sup_b = tokio::spawn(supervise_session_lifecycle(
        ViewerOptions {
            match_resolution: false,
            addr: addr_b,
            fingerprint: Some(fp_b),
            token: Some(tok_b),
            alias: None,
            tofu: false,
            persist_known_host: false,
            headless_frames: None,
            encoder_label: "libx264".to_string(),
            enable_input: true,
            auto_reconnect: true,
            fullscreen: false,
            osd: false,
        },
        (sess_b, parsed_b, dec_b),
        shared_b,
        ui_rx_b,
        "test",
        ReconnectPolicy::new(Duration::from_millis(50), Duration::from_millis(100)),
        Some(ev_tx_b),
    ));
    let _ = sup_b.await;
    let mut events_b = Vec::new();
    while let Ok(ev) = ev_rx_b.try_recv() {
        events_b.push(ev);
    }
    assert!(
        !events_b
            .iter()
            .any(|e| matches!(e, SupervisorEvent::Reconnecting(_))),
        "takeover eviction must never trigger reconnect: {events_b:?}"
    );
    assert!(
        events_b.contains(&SupervisorEvent::Stopped(DisconnectKind::EvictedByTakeover)),
        "expected EvictedByTakeover stop, got {events_b:?}"
    );
    let host_b = host_task_b.await.expect("host_task_b");
    host_b.close();

    // Part C: Auth / cert mismatch on reconnect stops immediately after 1 attempt.
    let id_c1 = HostIdentity::generate().expect("identity C1");
    let fp_c1 = id_c1.fingerprint_sha256.clone();
    let tok_c = id_c1.pairing_token.clone();
    let id_c2 = HostIdentity::generate()
        .expect("identity C2")
        .with_token(tok_c.clone());
    let info_c = HostInfo {
        host_name: "cert-change-host".to_string(),
        width: 320,
        height: 240,
        codec: VideoCodec::H264,
        encoder_name: "libx264".to_string(),
        chroma: ChromaFormat::Yuv420,
    };
    let host_c1 = QuicHost::bind(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        id_c1,
        info_c.clone(),
    )
    .expect("bind host_c1");
    let addr_c = host_c1.local_addr().expect("addr_c");
    let host_task_c = tokio::spawn(async move {
        let s1 = host_c1.accept().await.expect("accept c1");
        tokio::time::sleep(Duration::from_millis(40)).await;
        s1.handle().close(CLOSE_CODE_NORMAL, b"host restarting");
        drop(s1);
        host_c1.close();
        drop(host_c1);
        tokio::time::sleep(Duration::from_millis(80)).await;
        let host_c2 = loop {
            match QuicHost::bind(addr_c, id_c2.clone(), info_c.clone()) {
                Ok(h) => break h,
                Err(_) => tokio::time::sleep(Duration::from_millis(40)).await,
            }
        };
        let _ = tokio::time::timeout(Duration::from_secs(2), host_c2.accept()).await;
        host_c2
    });
    let (sess_c, wel_c) = connect_client_session(
        addr_c,
        Some(&fp_c1),
        Some(&tok_c),
        None,
        false,
        false,
        "auth-v",
    )
    .await
    .expect("connect C");
    let parsed_c = parse_welcome_info(wel_c, "libx264").expect("welcome C");
    let dec_c = FfmpegH264Decoder::new_for_codec(parsed_c.host_codec).expect("dec C");
    let shared_c = Arc::new(ViewerUiShared::new(
        parsed_c.host_name.clone(),
        parsed_c.encoder_label.clone(),
    ));
    let (_ui_tx_c, ui_rx_c) = tokio::sync::watch::channel(false);
    let (ev_tx_c, mut ev_rx_c) = mpsc::unbounded_channel();
    let sup_c = tokio::spawn(supervise_session_lifecycle(
        ViewerOptions {
            match_resolution: false,
            addr: addr_c,
            fingerprint: Some(fp_c1),
            token: Some(tok_c),
            alias: None,
            tofu: false,
            persist_known_host: false,
            headless_frames: None,
            encoder_label: "libx264".to_string(),
            enable_input: true,
            auto_reconnect: true,
            fullscreen: false,
            osd: false,
        },
        (sess_c, parsed_c, dec_c),
        shared_c,
        ui_rx_c,
        "test",
        ReconnectPolicy::new(Duration::from_millis(250), Duration::from_millis(500)),
        Some(ev_tx_c),
    ));
    let _ = sup_c.await;
    let mut events_c = Vec::new();
    while let Ok(ev) = ev_rx_c.try_recv() {
        events_c.push(ev);
    }
    assert_eq!(
        events_c,
        vec![
            SupervisorEvent::Connected(1),
            SupervisorEvent::Reconnecting(1),
            SupervisorEvent::Stopped(DisconnectKind::AuthRejected),
        ]
    );
    let host_c2 = host_task_c.await.expect("host_task_c");
    host_c2.close();
}

#[test]
fn next_monitor_index_cycles_and_ignores_single_monitor() {
    assert_eq!(next_monitor_index(&[], 0), None);
    let single = vec![MonitorInfoMsg {
        index: 0,
        name: "eDP-1".to_string(),
        width: 1920,
        height: 1080,
        is_primary: true,
    }];
    assert_eq!(next_monitor_index(&single, 0), None);
    assert_eq!(format_monitor_badge(&single, 0), None);

    let dual = vec![
        MonitorInfoMsg {
            index: 0,
            name: "\\\\.\\DISPLAY1".to_string(),
            width: 1920,
            height: 1080,
            is_primary: false,
        },
        MonitorInfoMsg {
            index: 2,
            name: "\\\\.\\DISPLAY3".to_string(),
            width: 2560,
            height: 1440,
            is_primary: true,
        },
    ];
    assert_eq!(next_monitor_index(&dual, 0), Some(2));
    assert_eq!(next_monitor_index(&dual, 2), Some(0));
    assert_eq!(next_monitor_index(&dual, 99), Some(2));
    assert_eq!(
        format_monitor_badge(&dual, 2).as_deref(),
        Some("Mon 2/2: DISPLAY3")
    );
}

#[test]
fn viewer_title_displays_multi_monitor_badge() {
    let badge = Some("Mon 1/2: HDMI-1");
    let base = ViewerTitleParams {
        host_name: "msi",
        stream_w: 1920,
        stream_h: 1080,
        encoder_label: "hevc_nvenc",
        one_to_one: false,
        fullscreen: false,
        enable_input: true,
        grabbed: false,
        host_locked: false,
        input_blocked: false,
        reconnect_banner: None,
        monitor_badge: badge,
        report: None,
    };
    let t_ctrl = format_viewer_title(&base);
    assert!(t_ctrl.starts_with("[Mon 1/2: HDMI-1] LocalDesk | msi (1920x1080)"));
    assert!(t_ctrl.contains("C+S+M=Mon"));

    let t_view = format_viewer_title(&ViewerTitleParams {
        enable_input: false,
        ..base
    });
    assert!(t_view.contains("M=Mon"));

    let t_grab = format_viewer_title(&ViewerTitleParams {
        grabbed: true,
        ..base
    });
    assert!(t_grab.starts_with("[GRABBED | 2xRCtrl=Release] [Mon 1/2: HDMI-1]"));
}

#[test]
fn viewer_title_displays_fullscreen_badge_and_hint() {
    let base = ViewerTitleParams {
        host_name: "msi",
        stream_w: 1920,
        stream_h: 1080,
        encoder_label: "hevc_nvenc",
        one_to_one: false,
        fullscreen: true,
        enable_input: true,
        grabbed: false,
        host_locked: false,
        input_blocked: false,
        reconnect_banner: None,
        monitor_badge: None,
        report: None,
    };
    let fs_ctrl = format_viewer_title(&base);
    assert!(fs_ctrl.starts_with("[FS] LocalDesk | msi (1920x1080)"));
    assert!(fs_ctrl.contains("C+S+F=FS"));

    let fs_view = format_viewer_title(&ViewerTitleParams {
        enable_input: false,
        reconnect_banner: Some("RECONNECTING"),
        ..base
    });
    assert!(fs_view.contains("[FS] LocalDesk"));

    let blocked = format_viewer_title(&ViewerTitleParams {
        input_blocked: true,
        ..base
    });
    assert!(blocked.starts_with("[INPUT BLOCKED] [FS] LocalDesk"));
}

#[test]
fn osd_toggle_shortcut_respects_mode_and_grab_isolation() {
    let ctrl_shift = Mod::LCTRLMOD | Mod::LSHIFTMOD;
    assert!(is_osd_toggle_shortcut(
        true,
        false,
        false,
        Some(Keycode::I),
        ctrl_shift
    ));
    assert!(!is_osd_toggle_shortcut(
        true,
        true,
        false,
        Some(Keycode::I),
        ctrl_shift
    ));
    assert!(!is_osd_toggle_shortcut(
        true,
        false,
        true,
        Some(Keycode::I),
        ctrl_shift
    ));
    assert!(!is_osd_toggle_shortcut(
        true,
        false,
        false,
        Some(Keycode::I),
        Mod::NOMOD
    ));
    assert!(is_osd_toggle_shortcut(
        false,
        false,
        false,
        Some(Keycode::I),
        Mod::NOMOD
    ));
    assert!(!is_osd_toggle_shortcut(
        false,
        false,
        true,
        Some(Keycode::I),
        Mod::NOMOD
    ));
}

#[test]
fn overlay_cursor_pos_uses_local_prediction_only_when_controlling() {
    let local = Some((0.25, 0.75));
    let remote = Some((0.80, 0.20));
    let predicted = Some(OverlayPosition::Predicted(0.25, 0.75));
    let reported = Some(OverlayPosition::Reported(0.80, 0.20));
    assert_eq!(OverlayPosition::resolve(true, local, remote), predicted);
    assert_eq!(OverlayPosition::resolve(true, None, remote), reported);
    assert_eq!(OverlayPosition::resolve(false, local, remote), reported);
    assert_eq!(OverlayPosition::resolve(false, local, None), None);
}

#[test]
fn overlay_cursor_round_trips_window_and_reported_pixels() {
    for (view, extent) in [
        (1, 1),
        (1920, 1920),
        (1280, 2560),
        (1280, 3840),
        (2560, 1280),
        (1365, 1920),
    ] {
        let viewport = (100, 20, view, view);
        let frame = (extent, extent);
        for i in 0..view {
            let point = (100 + i as i32, 20 + i as i32);
            let (x, y) = window_pos_to_normalized(point.0, point.1, viewport).unwrap();
            let local = OverlayPosition::Predicted(x, y);
            assert_eq!(local.in_viewport(frame, viewport), point);

            let pixel = (i * extent + view / 2) / view;
            let pixel = pixel.min(extent - 1);
            assert_eq!(localdesk_core::input_pixel(x, extent), pixel);
            let n = pixel as f32 / (extent - 1).max(1) as f32;
            let remote = OverlayPosition::Reported(n, n);
            let offset = ((pixel * view + extent / 2) / extent).min(view - 1) as i32;
            assert_eq!(
                remote.in_viewport(frame, viewport),
                (100 + offset, 20 + offset)
            );
        }
    }
}

#[test]
fn cursor_rect_rounds_half_pixels_before_clipping_or_flipping_the_y_axis() {
    let frame = (2560, 1440);
    let viewport = (0, 40, 1280, 720);
    for position in [
        OverlayPosition::Predicted(32.0 / 1280.0, 32.0 / 720.0),
        OverlayPosition::Reported(64.0 / 2559.0, 64.0 / 1439.0),
    ] {
        assert_eq!(
            position.cursor_rect(frame, viewport, (23, 25), (1, 5)),
            Rect::new(31, 69, 12, 13)
        );
    }
    let edge = OverlayPosition::Predicted(0.0, 0.0);
    assert_eq!(
        edge.cursor_rect(frame, viewport, (24, 24), (7, 13)),
        Rect::new(-4, 33, 12, 12)
    );
    assert_eq!(
        edge.cursor_rect(frame, (0, 0, 320, 180), (1, 1), (0, 0)),
        Rect::new(0, 0, 1, 1)
    );
}

fn benchmark_cursor_position(i: usize) -> OverlayPosition {
    OverlayPosition::Reported((i % 100) as f32 / 100.0, ((i * 3) % 100) as f32 / 100.0)
}

#[test]
fn viewer_event_wait_ms_bounds_coalescer_clip_and_osd() {
    assert_eq!(viewer_event_wait_ms(None, None, None), 100);
    assert_eq!(
        viewer_event_wait_ms(Some(Duration::ZERO), Some(Duration::from_millis(50)), None),
        0
    );
    assert_eq!(
        viewer_event_wait_ms(Some(Duration::from_micros(400)), None, None),
        1
    );
    assert_eq!(
        viewer_event_wait_ms(
            Some(Duration::from_millis(4)),
            Some(Duration::from_millis(250)),
            Some(Duration::from_millis(40))
        ),
        4
    );
    assert_eq!(
        viewer_event_wait_ms(
            None,
            Some(Duration::from_millis(250)),
            Some(Duration::from_millis(40))
        ),
        40
    );

    let t0 = Instant::now();
    let mut c = MouseCoalescer::new(Duration::from_millis(4));
    assert_eq!(c.next_due_in(t0), None);
    assert!(c.push_move(0.1, 0.1, t0).is_some());
    assert!(c.push_move(0.2, 0.2, t0 + Duration::from_millis(1)).is_none());
    assert_eq!(
        c.next_due_in(t0 + Duration::from_millis(1)),
        Some(Duration::from_millis(3))
    );
    assert_eq!(
        c.next_due_in(t0 + Duration::from_millis(5)),
        Some(Duration::ZERO)
    );
}


#[cfg(target_os = "linux")]
#[test]
#[ignore = "benchmark"]
fn bench_decode_render_variants_1440p() {
    use super::bench::classify_center_patch;
    use localdesk_core::{
        percentile_f64, ScreenCapturer, SyntheticCapturer, VideoDecoder, VideoEncoder,
    };
    use localdesk_media::{DecodedFrame, EncoderConfig, EncoderPreference, FfmpegH264Decoder, FfmpegH264Encoder};
    use sdl2::pixels::PixelFormatEnum;

    let _ = sdl2::hint::set("SDL_HINT_RENDER_VSYNC", "0");
    let _ = sdl2::hint::set("SDL_HINT_RENDER_DRIVER", "opengl");
    let sdl = sdl2::init().expect("SDL init (ensure DISPLAY/XAUTHORITY are set)");
    let video = sdl.video().expect("SDL video");
    let _ = video.gl_set_swap_interval(sdl2::video::SwapInterval::Immediate);

    let w = 2560u32;
    let h = 1440u32;
    let warmup = 15usize;
    let n_frames = 180usize;

    for (chroma_name, chroma) in [("4:4:4", ChromaFormat::Yuv444), ("4:2:0", ChromaFormat::Yuv420)] {
        let mut cap = SyntheticCapturer::new(w, h);
        let mut enc = FfmpegH264Encoder::new(EncoderConfig {
            allow_intra_refresh: true,
            width: w,
            height: h,
            fps: 60,
            bitrate_kbps: 20_000,
            chroma,
            preference: EncoderPreference::HevcNvenc,
        })
        .expect("NVENC HEVC encoder");

        let mut packets = Vec::with_capacity(warmup + n_frames);
        for i in 0..(warmup + n_frames) {
            let raw = cap.next_frame().unwrap().unwrap();
            let pkt = enc.encode(&raw, i == 0).unwrap();
            packets.push(pkt);
        }
        eprintln!(
            "\n=== 1440p Variant A/B/C Benchmark ({chroma_name}, {}) ===",
            enc.name()
        );

        // Variant A (NV12_DIRECT=0 + SDL) and Variant B (NV12_DIRECT=1 + SDL, 4:2:0 only)
        let cpu_modes: Vec<(&str, &str)> = if matches!(chroma, ChromaFormat::Yuv420) {
            vec![
                ("Variant A (CPU Sws I420 + SDL)", "0"),
                ("Variant B (Direct NV12 + SDL)", "1"),
            ]
        } else {
            vec![("Variant A (CPU AVX2 YUV444->BGRA + SDL)", "0")]
        };

        let mut cached_cpu_frames = Vec::new();
        for (label, nv12_env) in cpu_modes {
            std::env::set_var("LOCALDESK_DECODE_NV12_DIRECT", nv12_env);
            let mut dec = FfmpegH264Decoder::new_for_codec(VideoCodec::Hevc).unwrap();
            let win = video
                .window(label, 1280, 720)
                .position_centered()
                .build()
                .unwrap();
            let mut canvas = win.into_canvas().accelerated().build().unwrap();
            let tc = canvas.texture_creator();
            let mut tex = tc
                .create_texture_streaming(PixelFormatEnum::IYUV, w, h)
                .unwrap();
            let mut tw = w;
            let mut th = h;
            let mut tfmt = PixelFormat::I420;

            let mut dec_ms = Vec::with_capacity(n_frames);
            let mut prs_ms = Vec::with_capacity(n_frames);
            let mut tot_ms = Vec::with_capacity(n_frames);
            let mut patch_ns = Vec::with_capacity(n_frames);

            for (idx, pkt) in packets.iter().enumerate() {
                let t0 = Instant::now();
                let raw = dec.decode(pkt).unwrap();
                let t1 = Instant::now();
                let tp0 = Instant::now();
                let _ = classify_center_patch(&raw);
                let tp1 = Instant::now();
                let _ = present_frame(
                    &mut canvas,
                    &mut SdlTexTarget {
                        creator: &tc,
                        texture: &mut tex,
                        tex_w: &mut tw,
                        tex_h: &mut th,
                        tex_format: &mut tfmt,
                    },
                    &raw,
                    None,
                    None,
                )
                .unwrap();
                canvas.present();
                let t2 = Instant::now();
                if idx == warmup {
                    cached_cpu_frames.push(raw);
                }
                if idx >= warmup {
                    dec_ms.push((t1 - t0).as_secs_f64() * 1000.0);
                    prs_ms.push((t2 - t1).as_secs_f64() * 1000.0);
                    tot_ms.push((t2 - t0).as_secs_f64() * 1000.0);
                    patch_ns.push((tp1 - tp0).as_nanos() as f64);
                }
            }
            dec_ms.sort_by(|a, b| a.total_cmp(b));
            prs_ms.sort_by(|a, b| a.total_cmp(b));
            tot_ms.sort_by(|a, b| a.total_cmp(b));
            patch_ns.sort_by(|a, b| a.total_cmp(b));
            eprintln!(
                "  {label} [dec={}] : dec P50/P95={:.2}/{:.2}ms  prs P50/P95={:.2}/{:.2}ms  tot P50/P95/P99={:.2}/{:.2}/{:.2}ms  patch_probe P50={:.1}us",
                dec.name(),
                percentile_f64(&dec_ms, 0.50), percentile_f64(&dec_ms, 0.95),
                percentile_f64(&prs_ms, 0.50), percentile_f64(&prs_ms, 0.95),
                percentile_f64(&tot_ms, 0.50), percentile_f64(&tot_ms, 0.95), percentile_f64(&tot_ms, 0.99),
                percentile_f64(&patch_ns, 0.50) / 1000.0
            );
        }
        std::env::remove_var("LOCALDESK_DECODE_NV12_DIRECT");

        // Variant C: Zero-Copy NVDEC AV_PIX_FMT_CUDA -> OpenGL CudaGlPresenter
        {
            let mut dec = FfmpegH264Decoder::new_for_codec(VideoCodec::Hevc).unwrap();
            let mut gl = crate::cuda_gl::CudaGlPresenter::new(
                &video,
                "Variant C (CUDA->GL Zero-Copy)",
                1280,
                720,
                false,
            )
            .expect("CudaGlPresenter init");

            let mut dec_ms = Vec::with_capacity(n_frames);
            let mut prs_ms = Vec::with_capacity(n_frames);
            let mut tot_ms = Vec::with_capacity(n_frames);
            let mut patch_ns = Vec::with_capacity(n_frames);
            let mut cpu_via_gl_ms = Vec::with_capacity(30);

            for (idx, pkt) in packets.iter().enumerate() {
                let t0 = Instant::now();
                let (frame, _ts) = dec.decode_frame_with_timestamps(pkt, true).unwrap();
                let t1 = Instant::now();
                match frame {
                    DecodedFrame::Cuda(cu) => {
                        let tp0 = Instant::now();
                        let _ = gl.sample_cuda_center_rgb(&cu).unwrap();
                        let tp1 = Instant::now();
                        gl.present_cuda(&cu, None, None, None).unwrap();
                        let t2 = Instant::now();
                        if idx >= warmup {
                            dec_ms.push((t1 - t0).as_secs_f64() * 1000.0);
                            prs_ms.push((t2 - t1).as_secs_f64() * 1000.0);
                            tot_ms.push((t2 - t0).as_secs_f64() * 1000.0);
                            patch_ns.push((tp1 - tp0).as_nanos() as f64);
                        }
                    }
                    DecodedFrame::Cpu(_) => {
                        panic!("expected DecodedFrame::Cuda from NVDEC for Variant C");
                    }
                }
            }
            if let Some(sample_cpu) = cached_cpu_frames.first() {
                for _ in 0..30 {
                    let t0 = Instant::now();
                    gl.present_cpu(sample_cpu, None, None, None).unwrap();
                    cpu_via_gl_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
                }
            }
            dec_ms.sort_by(|a, b| a.total_cmp(b));
            prs_ms.sort_by(|a, b| a.total_cmp(b));
            tot_ms.sort_by(|a, b| a.total_cmp(b));
            patch_ns.sort_by(|a, b| a.total_cmp(b));
            cpu_via_gl_ms.sort_by(|a, b| a.total_cmp(b));
            eprintln!(
                "  Variant C (CUDA->GL Zero-Copy) [dec={}] : dec P50/P95={:.2}/{:.2}ms  prs P50/P95={:.2}/{:.2}ms  tot P50/P95/P99={:.2}/{:.2}/{:.2}ms  patch_probe P50={:.1}us",
                dec.name(),
                percentile_f64(&dec_ms, 0.50), percentile_f64(&dec_ms, 0.95),
                percentile_f64(&prs_ms, 0.50), percentile_f64(&prs_ms, 0.95),
                percentile_f64(&tot_ms, 0.50), percentile_f64(&tot_ms, 0.95), percentile_f64(&tot_ms, 0.99),
                percentile_f64(&patch_ns, 0.50) / 1000.0
            );
            if !cpu_via_gl_ms.is_empty() {
                eprintln!(
                    "  Variant B' (CPU Frame -> CudaGlPresenter::present_cpu) : prs P50/P95={:.2}/{:.2}ms",
                    percentile_f64(&cpu_via_gl_ms, 0.50), percentile_f64(&cpu_via_gl_ms, 0.95)
                );
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "benchmark"]
fn bench_honest_ab_1440p_444_interleaved_5x() {
    use localdesk_core::{percentile_f64, FineTextCapturer, VideoDecoder, VideoEncoder};
    use localdesk_media::{
        DecodedFrame, EncoderConfig, EncoderPreference, FfmpegH264Decoder, FfmpegH264Encoder,
    };
    use sdl2::pixels::PixelFormatEnum;

    #[derive(Clone)]
    struct RoundStats {
        cold_f0_submit_ms: f64,
        cold_f0_sync_ms: f64,
        dec_p50: f64,
        dec_p95: f64,
        prs_sub_p50: f64,
        prs_sub_p95: f64,
        gl_fin_p50: f64,
        gl_fin_p95: f64,
        tot_sub_p50: f64,
        tot_sub_p95: f64,
        tot_sub_max: f64,
        tot_sync_p50: f64,
        tot_sync_p95: f64,
        tot_sync_max: f64,
        steady_sub_p50: f64,
        steady_sync_p50: f64,
    }

    let summarize_round = |dec: &[f64],
                           prs_sub: &[f64],
                           gl_fin: &[f64],
                           tot_sub: &[f64],
                           tot_sync: &[f64]|
     -> RoundStats {
        let s = |v: &[f64]| {
            let mut c = v.to_vec();
            c.sort_by(|a, b| a.total_cmp(b));
            c
        };
        let sd = s(dec);
        let sp = s(prs_sub);
        let sg = s(gl_fin);
        let sts = s(tot_sub);
        let stf = s(tot_sync);
        let st_sub_steady = s(&tot_sub[10..]);
        let st_sync_steady = s(&tot_sync[10..]);
        RoundStats {
            cold_f0_submit_ms: tot_sub[0],
            cold_f0_sync_ms: tot_sync[0],
            dec_p50: percentile_f64(&sd, 0.50),
            dec_p95: percentile_f64(&sd, 0.95),
            prs_sub_p50: percentile_f64(&sp, 0.50),
            prs_sub_p95: percentile_f64(&sp, 0.95),
            gl_fin_p50: percentile_f64(&sg, 0.50),
            gl_fin_p95: percentile_f64(&sg, 0.95),
            tot_sub_p50: percentile_f64(&sts, 0.50),
            tot_sub_p95: percentile_f64(&sts, 0.95),
            tot_sub_max: *sts.last().unwrap_or(&0.0),
            tot_sync_p50: percentile_f64(&stf, 0.50),
            tot_sync_p95: percentile_f64(&stf, 0.95),
            tot_sync_max: *stf.last().unwrap_or(&0.0),
            steady_sub_p50: percentile_f64(&st_sub_steady, 0.50),
            steady_sync_p50: percentile_f64(&st_sync_steady, 0.50),
        }
    };

    let _ = sdl2::hint::set("SDL_HINT_RENDER_VSYNC", "0");
    let _ = sdl2::hint::set("SDL_HINT_RENDER_DRIVER", "opengl");
    let sdl = sdl2::init().expect("SDL init (ensure DISPLAY/XAUTHORITY are set)");
    let video = sdl.video().expect("SDL video");
    let _ = video.gl_set_swap_interval(sdl2::video::SwapInterval::Immediate);

    let w = 2560u32;
    let h = 1440u32;
    let n_frames = 120usize;
    let rounds = 5usize;

    let base = FineTextCapturer::new(w, h);
    let base_bytes = base.base_bgra();
    let stride = (w * 4) as usize;

    let mut enc = FfmpegH264Encoder::new(EncoderConfig {
        allow_intra_refresh: true,
        width: w,
        height: h,
        fps: 60,
        bitrate_kbps: 20_000,
        chroma: ChromaFormat::Yuv444,
        preference: EncoderPreference::HevcNvenc,
    })
    .expect("NVENC HEVC 4:4:4 encoder");

    let mut packets = Vec::with_capacity(n_frames);
    for i in 0..n_frames {
        let shift_rows = (i * 12) % (h as usize);
        let split = shift_rows * stride;
        let mut data = Vec::with_capacity(base_bytes.len());
        data.extend_from_slice(&base_bytes[split..]);
        data.extend_from_slice(&base_bytes[..split]);
        let raw = RawFrame {
            seq: i as u64,
            width: w,
            height: h,
            stride: w * 4,
            format: PixelFormat::Bgra,
            data,
            dirty_rects: Vec::new(),
            capture_us: (i as u64) * 16_666,
        };
        packets.push(enc.encode(&raw, i == 0).unwrap());
    }

    let idr_kb = packets[0].payload.len() as f64 / 1024.0;
    let p_bytes: usize = packets[1..].iter().map(|p| p.payload.len()).sum();
    let avg_p_kb = p_bytes as f64 / ((n_frames - 1) as f64 * 1024.0);
    let max_pkt_kb = packets.iter().map(|p| p.payload.len()).max().unwrap_or(0) as f64 / 1024.0;
    let total_bytes: usize = packets.iter().map(|p| p.payload.len()).sum();
    let eff_mbps = (total_bytes as f64 * 8.0) / (n_frames as f64 / 60.0) / 1_000_000.0;

    eprintln!(
        "\n=== Honest Interleaved 5x 1440p 4:4:4 Scrolling-Text Benchmark ==="
    );
    eprintln!(
        "Workload: FineTextCapturer 2560x1440 vertical scroll (12px/f, {} frames @ 60fps, cursor overlay ON, sample_cuda_center_rgb OFF)",
        n_frames
    );
    eprintln!(
        "Stream: {} idr={:.1}KB avg_P={:.1}KB max_pkt={:.1}KB effective_bitrate={:.2}Mbps",
        enc.name(),
        idr_kb,
        avg_p_kb,
        max_pkt_kb,
        eff_mbps
    );

    let mut cursor_rgba = vec![0u8; 32 * 32 * 4];
    for px in cursor_rgba.as_chunks_mut::<4>().0 {
        px[0] = 255;
        px[1] = 255;
        px[2] = 255;
        px[3] = 220;
    }
    let mut cursor_bgra = cursor_rgba.clone();
    for px in cursor_bgra.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }

    let mut before_rounds = Vec::with_capacity(rounds);
    let mut after_rounds = Vec::with_capacity(rounds);

    for r in 0..rounds {
        // --- A: Before (CPU Readback + AVX2 BGRA + SDL OpenGL + ViewCursorOverlay + glFinish) ---
        {
            std::env::remove_var("LOCALDESK_DECODE_NV12_DIRECT");
            let mut dec = FfmpegH264Decoder::new_for_codec(VideoCodec::Hevc).unwrap();
            let win = video
                .window("Honest A: Before SDL", 1280, 720)
                .position_centered()
                .opengl()
                .build()
                .unwrap();
            let mut canvas = win.into_canvas().accelerated().build().unwrap();
            let gl_fin_ptr = video.gl_get_proc_address("glFinish");
            let gl_finish: Option<unsafe extern "C" fn()> = if gl_fin_ptr.is_null() {
                None
            } else {
                Some(unsafe { std::mem::transmute::<*const (), unsafe extern "C" fn()>(gl_fin_ptr) })
            };
            let tc = canvas.texture_creator();
            let mut tex = tc
                .create_texture_streaming(PixelFormatEnum::IYUV, w, h)
                .unwrap();
            let mut cur_tex = tc
                .create_texture_streaming(PixelFormatEnum::BGRA32, 32, 32)
                .unwrap();
            cur_tex.set_blend_mode(sdl2::render::BlendMode::Blend);
            cur_tex.update(None, &cursor_bgra, 32 * 4).unwrap();
            let mut tw = w;
            let mut th = h;
            let mut tfmt = PixelFormat::I420;

            let (mut dec_v, mut prs_v, mut fin_v, mut tots_v, mut totf_v) =
                (Vec::with_capacity(n_frames), Vec::with_capacity(n_frames), Vec::with_capacity(n_frames), Vec::with_capacity(n_frames), Vec::with_capacity(n_frames));
            for (i, pkt) in packets.iter().enumerate() {
                let t0 = Instant::now();
                let raw = dec.decode(pkt).unwrap();
                let t1 = Instant::now();
                let ov = ViewCursorOverlay {
                    tex: &cur_tex,
                    shape_w: 32,
                    shape_h: 32,
                    hotspot_x: 2,
                    hotspot_y: 2,
                    position: benchmark_cursor_position(i),
                };
                let _ = present_frame(
                    &mut canvas,
                    &mut SdlTexTarget {
                        creator: &tc,
                        texture: &mut tex,
                        tex_w: &mut tw,
                        tex_h: &mut th,
                        tex_format: &mut tfmt,
                    },
                    &raw,
                    None,
                    Some(&ov),
                )
                .unwrap();
                let t2 = Instant::now();
                if let Some(gf) = gl_finish {
                    unsafe { gf() };
                }
                let t3 = Instant::now();
                dec_v.push((t1 - t0).as_secs_f64() * 1000.0);
                prs_v.push((t2 - t1).as_secs_f64() * 1000.0);
                fin_v.push((t3 - t2).as_secs_f64() * 1000.0);
                tots_v.push((t2 - t0).as_secs_f64() * 1000.0);
                totf_v.push((t3 - t0).as_secs_f64() * 1000.0);
            }
            let st = summarize_round(&dec_v, &prs_v, &fin_v, &tots_v, &totf_v);
            eprintln!(
                "  [Round {}/A Before SDL  ] cold_f0(sub/sync)={:.2}/{:.2}ms  dec(50/95)={:.2}/{:.2}  prs_sub={:.2}/{:.2}  glFinish+={:.2}/{:.2}  tot_sub(50/95/max)={:.2}/{:.2}/{:.2}  tot_sync(50/95/max)={:.2}/{:.2}/{:.2}  steady_f10+(sub/sync)={:.2}/{:.2}",
                r + 1,
                st.cold_f0_submit_ms, st.cold_f0_sync_ms,
                st.dec_p50, st.dec_p95,
                st.prs_sub_p50, st.prs_sub_p95,
                st.gl_fin_p50, st.gl_fin_p95,
                st.tot_sub_p50, st.tot_sub_p95, st.tot_sub_max,
                st.tot_sync_p50, st.tot_sync_p95, st.tot_sync_max,
                st.steady_sub_p50, st.steady_sync_p50,
            );
            before_rounds.push(st);
        }

        // --- B: After (NVDEC AV_PIX_FMT_CUDA -> CudaGlPresenter + GlCursorOverlay + glFinish) ---
        {
            let mut dec = FfmpegH264Decoder::new_for_codec(VideoCodec::Hevc).unwrap();
            let mut gl = crate::cuda_gl::CudaGlPresenter::new(
                &video,
                "Honest B: After CUDA-GL",
                1280,
                720,
                false,
            )
            .expect("CudaGlPresenter init (run with PRIME env for test binary)");
            let gl_fin_ptr = video.gl_get_proc_address("glFinish");
            let gl_finish: Option<unsafe extern "C" fn()> = if gl_fin_ptr.is_null() {
                None
            } else {
                Some(unsafe { std::mem::transmute::<*const (), unsafe extern "C" fn()>(gl_fin_ptr) })
            };

            let (mut dec_v, mut prs_v, mut fin_v, mut tots_v, mut totf_v) =
                (Vec::with_capacity(n_frames), Vec::with_capacity(n_frames), Vec::with_capacity(n_frames), Vec::with_capacity(n_frames), Vec::with_capacity(n_frames));
            for (i, pkt) in packets.iter().enumerate() {
                let t0 = Instant::now();
                let (frame, _ts) = dec.decode_frame_with_timestamps(pkt, true).unwrap();
                let t1 = Instant::now();
                let cu = match frame {
                    DecodedFrame::Cuda(cu) => cu,
                    DecodedFrame::Cpu(_) => panic!("expected DecodedFrame::Cuda"),
                };
                let ov = crate::cuda_gl::GlCursorOverlay {
                    shape_version: 1,
                    width: 32,
                    height: 32,
                    rgba: &cursor_rgba,
                    hotspot_x: 2,
                    hotspot_y: 2,
                    position: benchmark_cursor_position(i),
                };
                gl.present_cuda(&cu, None, Some(&ov), None).unwrap();
                let t2 = Instant::now();
                if let Some(gf) = gl_finish {
                    unsafe { gf() };
                }
                let t3 = Instant::now();
                dec_v.push((t1 - t0).as_secs_f64() * 1000.0);
                prs_v.push((t2 - t1).as_secs_f64() * 1000.0);
                fin_v.push((t3 - t2).as_secs_f64() * 1000.0);
                tots_v.push((t2 - t0).as_secs_f64() * 1000.0);
                totf_v.push((t3 - t0).as_secs_f64() * 1000.0);
            }
            let st = summarize_round(&dec_v, &prs_v, &fin_v, &tots_v, &totf_v);
            eprintln!(
                "  [Round {}/B After CUDA ] cold_f0(sub/sync)={:.2}/{:.2}ms  dec(50/95)={:.2}/{:.2}  prs_sub={:.2}/{:.2}  glFinish+={:.2}/{:.2}  tot_sub(50/95/max)={:.2}/{:.2}/{:.2}  tot_sync(50/95/max)={:.2}/{:.2}/{:.2}  steady_f10+(sub/sync)={:.2}/{:.2}",
                r + 1,
                st.cold_f0_submit_ms, st.cold_f0_sync_ms,
                st.dec_p50, st.dec_p95,
                st.prs_sub_p50, st.prs_sub_p95,
                st.gl_fin_p50, st.gl_fin_p95,
                st.tot_sub_p50, st.tot_sub_p95, st.tot_sub_max,
                st.tot_sync_p50, st.tot_sync_p95, st.tot_sync_max,
                st.steady_sub_p50, st.steady_sync_p50,
            );
            after_rounds.push(st);
        }
    }

    let min_med_max = |v: &[RoundStats], f: fn(&RoundStats) -> f64| -> (f64, f64, f64) {
        let mut vals: Vec<f64> = v.iter().map(f).collect();
        vals.sort_by(|a, b| a.total_cmp(b));
        (vals[0], vals[vals.len() / 2], vals[vals.len() - 1])
    };

    for (name, arr) in [("Before SDL (N=5)", &before_rounds), ("After CUDA-GL (N=5)", &after_rounds)] {
        let (ts_min, ts_med, ts_max) = min_med_max(arr, |s| s.tot_sub_p50);
        let (tf_min, tf_med, tf_max) = min_med_max(arr, |s| s.tot_sync_p50);
        let (f0_min, f0_med, f0_max) = min_med_max(arr, |s| s.cold_f0_sync_ms);
        let (d_min, d_med, d_max) = min_med_max(arr, |s| s.dec_p50);
        let (p_min, p_med, p_max) = min_med_max(arr, |s| s.prs_sub_p50);
        let (gf_min, gf_med, gf_max) = min_med_max(arr, |s| s.gl_fin_p50);
        eprintln!(
            "SUMMARY {name}: cold_f0_sync(min/med/max)={:.2}/{:.2}/{:.2}ms | dec_p50={:.2}/{:.2}/{:.2} | prs_sub_p50={:.2}/{:.2}/{:.2} | glFinish+_p50={:.2}/{:.2}/{:.2} | tot_sub_p50={:.2}/{:.2}/{:.2} | tot_sync_p50={:.2}/{:.2}/{:.2}",
            f0_min, f0_med, f0_max,
            d_min, d_med, d_max,
            p_min, p_med, p_max,
            gf_min, gf_med, gf_max,
            ts_min, ts_med, ts_max,
            tf_min, tf_med, tf_max,
        );
    }
}

#[test]
#[ignore = "requires GPU/display"]
fn osd_overlay_present_overhead_ab() {
    use crate::osd::{choose_osd_scale, format_osd_lines, OsdRasterCache, OsdSnapshot};
    use localdesk_core::{FineTextCapturer, VideoEncoder};
    use localdesk_media::{EncoderConfig, EncoderPreference, FfmpegH264Encoder};

    let pct = |sorted: &[f64], q: f64| -> f64 {
        let idx = localdesk_core::percentile_index(sorted.len(), q);
        sorted[idx.min(sorted.len() - 1)]
    };

    let _ = sdl2::hint::set("SDL_HINT_RENDER_VSYNC", "0");
    let _ = sdl2::hint::set("SDL_HINT_RENDER_DRIVER", "opengl");
    let sdl = sdl2::init().expect("SDL init (ensure DISPLAY/XAUTHORITY are set)");
    let video = sdl.video().expect("SDL video");
    let _ = video.gl_set_swap_interval(sdl2::video::SwapInterval::Immediate);

    let w = 2560u32;
    let h = 1440u32;
    let warmup = 30usize;
    let total_frames = 180usize;

    let base = FineTextCapturer::new(w, h);
    let base_bytes = base.base_bgra();
    let stride = (w * 4) as usize;
    let mut enc = FfmpegH264Encoder::new(EncoderConfig {
        allow_intra_refresh: true,
        width: w,
        height: h,
        fps: 60,
        bitrate_kbps: 20_000,
        chroma: ChromaFormat::Yuv444,
        preference: EncoderPreference::Auto,
    })
    .expect("video encoder");
    let codec = enc.codec();
    let mut packets = Vec::with_capacity(total_frames);
    for i in 0..total_frames {
        let split = ((i * 12) % (h as usize)) * stride;
        let mut data = Vec::with_capacity(base_bytes.len());
        data.extend_from_slice(&base_bytes[split..]);
        data.extend_from_slice(&base_bytes[..split]);
        let raw = RawFrame {
            seq: i as u64,
            width: w,
            height: h,
            stride: w * 4,
            format: PixelFormat::Bgra,
            data,
            dirty_rects: Vec::new(),
            capture_us: (i as u64) * 16_666,
        };
        packets.push(enc.encode(&raw, i == 0).unwrap());
    }

    let cursor_rgba = vec![220u8; 32 * 32 * 4];
    let mk_snap = |tick: usize| OsdSnapshot {
        width: w,
        height: h,
        chroma: "4:4:4",
        display_fps: Some(59.8 + (tick % 3) as f64 * 0.1),
        video_bitrate_kbps: Some(12_000.0 + (tick as f64) * 50.0),
        udp_rx_kbps: Some(12_300.0 + (tick as f64) * 50.0),
        udp_tx_kbps: Some(32.0),
        report: None,
        quic_rtt_ms: Some(1.4),
        ping_min_rtt_ms: Some(1.3),
        frames_dropped: 0,
        seq_gap_dropped: 0,
        pli_requests: 0,
        codec_errors: 0,
        recent_frames_dropped: 0,
        recent_pli_requests: 0,
        recent_codec_errors: 0,
        encoder: enc.name().to_string(),
        decoder: "hw".to_string(),
        renderer: OsdRenderer::Sdl("bench".into()),
        host_name: "bench-host".to_string(),
        fullscreen: false,
        grabbed: false,
        one_to_one: false,
        host_locked: false,
        reconnect_banner: None,
        monitor_badge: None,
        input_block_reason: None,
    };

    {
        let mut dec = FfmpegH264Decoder::new_for_codec(codec).unwrap();
        let win = video.window("OSD A/B: SDL", 1280, 720).resizable().build().unwrap();
        let mut canvas = win.into_canvas().accelerated().build().unwrap();
        let tc = canvas.texture_creator();
        let mut tex = tc.create_texture_streaming(PixelFormatEnum::IYUV, w, h).unwrap();
        let mut cur_tex = tc.create_texture_streaming(PixelFormatEnum::RGBA32, 32, 32).unwrap();
        cur_tex.update(None, &cursor_rgba, 32 * 4).unwrap();
        cur_tex.set_blend_mode(sdl2::render::BlendMode::Blend);
        let mut tw = w;
        let mut th = h;
        let mut tfmt = PixelFormat::I420;

        let mut off_prs = Vec::with_capacity(total_frames - warmup);
        for (i, pkt) in packets.iter().enumerate() {
            let raw = dec.decode(pkt).unwrap();
            let ov = ViewCursorOverlay {
                tex: &cur_tex,
                shape_w: 32,
                shape_h: 32,
                hotspot_x: 2,
                hotspot_y: 2,
                position: benchmark_cursor_position(i),
            };
            let t0 = Instant::now();
            let _ = present_frame(
                &mut canvas,
                &mut SdlTexTarget {
                    creator: &tc,
                    texture: &mut tex,
                    tex_w: &mut tw,
                    tex_h: &mut th,
                    tex_format: &mut tfmt,
                },
                &raw,
                None,
                Some(&ov),
            )
            .unwrap();
            let dt = t0.elapsed().as_secs_f64() * 1000.0;
            if i >= warmup {
                off_prs.push(dt);
            }
        }

        let mut dec = FfmpegH264Decoder::new_for_codec(codec).unwrap();
        let mut osd_cache = OsdRasterCache::new();
        let mut overlay_osd: Option<CachedOverlayOsd<'_>> = None;
        let mut on_prs = Vec::with_capacity(total_frames - warmup);
        for (i, pkt) in packets.iter().enumerate() {
            let raw = dec.decode(pkt).unwrap();
            let ov = ViewCursorOverlay {
                tex: &cur_tex,
                shape_w: 32,
                shape_h: 32,
                hotspot_x: 2,
                hotspot_y: 2,
                position: benchmark_cursor_position(i),
            };
            let t0 = Instant::now();
            if i % 30 == 0 {
                let (lw, lh) = canvas.window().size();
                let (dw, dh) = canvas.output_size().unwrap_or((lw, lh));
                let rows = format_osd_lines(&mk_snap(i / 30));
                if osd_cache.update(rows, choose_osd_scale(dw, dh, lw, lh)) {
                    let (ow, oh) = osd_cache.dimensions();
                    if let Some(c) = overlay_osd.as_mut().filter(|c| c.width == ow && c.height == oh) {
                        c.texture.update(None, osd_cache.rgba(), (ow as usize) * 4).unwrap();
                        c.version = osd_cache.version();
                    } else {
                        let mut t = tc.create_texture_streaming(PixelFormatEnum::RGBA32, ow, oh).unwrap();
                        t.update(None, osd_cache.rgba(), (ow as usize) * 4).unwrap();
                        t.set_blend_mode(sdl2::render::BlendMode::Blend);
                        overlay_osd = Some(CachedOverlayOsd {
                            version: osd_cache.version(),
                            width: ow,
                            height: oh,
                            texture: t,
                        });
                    }
                }
            }
            let osd_ref = overlay_osd.as_ref().map(|c| ViewOsdOverlay {
                tex: &c.texture,
                width: c.width,
                height: c.height,
            });
            let _ = present_frame(
                &mut canvas,
                &mut SdlTexTarget {
                    creator: &tc,
                    texture: &mut tex,
                    tex_w: &mut tw,
                    tex_h: &mut th,
                    tex_format: &mut tfmt,
                },
                &raw,
                osd_ref.as_ref(),
                Some(&ov),
            )
            .unwrap();
            let dt = t0.elapsed().as_secs_f64() * 1000.0;
            if i >= warmup {
                on_prs.push(dt);
            }
        }
        off_prs.sort_by(|a, b| a.total_cmp(b));
        on_prs.sort_by(|a, b| a.total_cmp(b));
        let off_p50 = pct(&off_prs, 0.50);
        let off_p95 = pct(&off_prs, 0.95);
        let on_p50 = pct(&on_prs, 0.50);
        let on_p95 = pct(&on_prs, 0.95);
        eprintln!(
            "OSD_AB_SDL   (1440p, 2Hz OSD): OFF P50/P95={off_p50:.3}/{off_p95:.3}ms | ON P50/P95={on_p50:.3}/{on_p95:.3}ms | delta P50={:+.3}ms P95={:+.3}ms",
            on_p50 - off_p50,
            on_p95 - off_p95,
        );
    }

    #[cfg(target_os = "linux")]
    {
        match crate::cuda_gl::CudaGlPresenter::new(
            &video,
            "OSD A/B: CUDA-GL",
            1280,
            720,
            false,
        ) {
            Ok(mut gl) => {
                let mut dec = FfmpegH264Decoder::new_for_codec(codec).unwrap();
                let mut off_prs = Vec::with_capacity(total_frames - warmup);
                let mut saw_cuda = false;
                for (i, pkt) in packets.iter().enumerate() {
                    let (frame, _) = dec.decode_frame_with_timestamps(pkt, true).unwrap();
                    let ov = crate::cuda_gl::GlCursorOverlay {
                        shape_version: 1,
                        width: 32,
                        height: 32,
                        rgba: &cursor_rgba,
                        hotspot_x: 2,
                        hotspot_y: 2,
                        position: benchmark_cursor_position(i),
                    };
                    let t0 = Instant::now();
                    match frame {
                        DecodedFrame::Cuda(cu) => {
                            saw_cuda = true;
                            gl.present_cuda(&cu, None, Some(&ov), None).unwrap();
                        }
                        DecodedFrame::Cpu(raw) => {
                            gl.present_cpu(&raw, None, Some(&ov), None).unwrap();
                        }
                    }
                    let dt = t0.elapsed().as_secs_f64() * 1000.0;
                    if i >= warmup {
                        off_prs.push(dt);
                    }
                }

                let mut dec = FfmpegH264Decoder::new_for_codec(codec).unwrap();
                let mut osd_cache = OsdRasterCache::new();
                let mut on_prs = Vec::with_capacity(total_frames - warmup);
                for (i, pkt) in packets.iter().enumerate() {
                    let (frame, _) = dec.decode_frame_with_timestamps(pkt, true).unwrap();
                    let ov = crate::cuda_gl::GlCursorOverlay {
                        shape_version: 1,
                        width: 32,
                        height: 32,
                        rgba: &cursor_rgba,
                        hotspot_x: 2,
                        hotspot_y: 2,
                        position: benchmark_cursor_position(i),
                    };
                    let t0 = Instant::now();
                    if i % 30 == 0 {
                        let (lw, lh) = gl.window().size();
                        let (dw, dh) = gl.window().drawable_size();
                        let rows = format_osd_lines(&mk_snap(i / 30));
                        let _ = osd_cache.update(rows, choose_osd_scale(dw, dh, lw, lh));
                    }
                    let (ow, oh) = osd_cache.dimensions();
                    let hud = crate::cuda_gl::GlHudOverlay {
                        version: osd_cache.version(),
                        width: ow,
                        height: oh,
                        rgba: osd_cache.rgba(),
                    };
                    match frame {
                        DecodedFrame::Cuda(cu) => {
                            gl.present_cuda(&cu, Some(&hud), Some(&ov), None).unwrap();
                        }
                        DecodedFrame::Cpu(raw) => {
                            gl.present_cpu(&raw, Some(&hud), Some(&ov), None).unwrap();
                        }
                    }
                    let dt = t0.elapsed().as_secs_f64() * 1000.0;
                    if i >= warmup {
                        on_prs.push(dt);
                    }
                }
                off_prs.sort_by(|a, b| a.total_cmp(b));
                on_prs.sort_by(|a, b| a.total_cmp(b));
                let off_p50 = pct(&off_prs, 0.50);
                let off_p95 = pct(&off_prs, 0.95);
                let on_p50 = pct(&on_prs, 0.50);
                let on_p95 = pct(&on_prs, 0.95);
                eprintln!(
                    "OSD_AB_CUDAGL(1440p, 2Hz OSD, cuda={saw_cuda}): OFF P50/P95={off_p50:.3}/{off_p95:.3}ms | ON P50/P95={on_p50:.3}/{on_p95:.3}ms | delta P50={:+.3}ms P95={:+.3}ms",
                    on_p50 - off_p50,
                    on_p95 - off_p95,
                );
            }
            Err(err) => {
                eprintln!("OSD_AB_CUDAGL skipped: {err}");
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod input_echo;

#[test]
fn viewer_l1_session_and_acyclic_boundary_fitness() {
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;

    let telemetry = include_str!("telemetry.rs");
    assert!(!telemetry.contains("struct AtomicConnState"));
    assert!(!telemetry.contains("enum ConnState"));
    let fields = include_str!("shared.rs")
        .split_once("struct ViewerUiShared {")
        .unwrap()
        .1
        .split_once("\n}")
        .unwrap()
        .0;
    for name in [
        "conn_state",
        "reconnect_banner",
        "ctrl_slot",
        "host_locked",
        "input_block_reason",
        "ui_closed",
    ] {
        assert!(
            !fields.contains(&format!("{name}:")),
            "independent field {name}"
        );
    }
    assert!(fields.lines().filter(|s| s.contains(':')).count() <= 13);
    let body = include_str!("sdl_loop.rs")
        .split_once("fn run_sdl_inner(")
        .unwrap()
        .1;
    let lines = body.lines().position(|s| s == "}").unwrap() + 1;
    assert!(lines <= 400, "run_sdl_inner grew to {lines} lines");

    type Graph = BTreeMap<String, BTreeSet<String>>;
    fn scan(dir: &Path, parent: Option<&str>, graph: &mut Graph) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_stem().unwrap().to_str().unwrap();
            if name == "tests" || name.ends_with("_tests") {
                continue;
            }
            let module = parent.unwrap_or(name);
            if path.is_dir() {
                scan(&path, Some(module), graph);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                let src = std::fs::read_to_string(&path).unwrap();
                let production = src.split("#[cfg(test)]").next().unwrap();
                let deps = graph.entry(module.to_owned()).or_default();
                for line in production.lines() {
                    let code = line.split("//").next().unwrap();
                    for tail in code.split("crate::").skip(1) {
                        let dep = tail
                            .split(|c: char| !c.is_alphanumeric() && c != '_')
                            .next()
                            .unwrap();
                        if !dep.is_empty() && dep != module {
                            deps.insert(dep.to_owned());
                        }
                    }
                }
            }
        }
    }

    let mut graph = Graph::new();
    scan(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        None,
        &mut graph,
    );
    let cuda = graph["cuda_gl"].clone();
    assert!(graph["viewport"].is_empty());
    // Kahn's algorithm, removing leaves from the dependency side.
    while !graph.is_empty() {
        let before = graph.len();
        let names: BTreeSet<_> = graph.keys().cloned().collect();
        graph.retain(|_, deps| !deps.is_disjoint(&names));
        assert!(graph.len() < before, "production module cycle in {graph:?}");
    }
    assert!(
        !cuda.contains("viewer") && !cuda.contains("osd"),
        "cuda_gl -> {cuda:?}"
    );
}

#[test]
fn workspace_and_app_layer_boundary_fitness() {
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    fn production(src: &str) -> String {
        src.split("#[cfg(test)]")
            .next()
            .unwrap()
            .lines()
            .map(|line| line.split("//").next().unwrap())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn check_module(path: &Path, forbidden: &str) {
        if path.is_dir() {
            for entry in fs::read_dir(path).unwrap() {
                let child = entry.unwrap().path();
                let stem = child.file_stem().unwrap().to_str().unwrap();
                if stem != "tests" && !stem.ends_with("_tests") {
                    check_module(&child, forbidden);
                }
            }
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let src = production(&fs::read_to_string(path).unwrap());
            if forbidden == "quinn" {
                let raw = fs::read_to_string(path).unwrap();
                let clean = raw.lines().map(|l| l.split("//").next().unwrap()).collect::<String>();
                let compact = clean.split_whitespace().collect::<String>();
                for name in ["quinn::", "structVideoReorderBuffer"] {
                    assert!(!compact.contains(name), "{} references {name}", path.display());
                }
            }
            let prefix = format!("{forbidden}::");
            let nested = format!("::{prefix}");
            for token in src.split(|c: char| !c.is_alphanumeric() && c != '_' && c != ':') {
                let module = token.strip_prefix("crate::")
                    .or_else(|| token.strip_prefix("super::super::"));
                assert!(
                    module != Some(forbidden) && !token.starts_with(&prefix)
                        && !token.contains(&nested),
                    "{} references {token}", path.display()
                );
            }
        }
    }

    let app = Path::new(env!("CARGO_MANIFEST_DIR"));
    check_module(&app.join("src/host"), "viewer");
    check_module(&app.join("src/host.rs"), "viewer");
    check_module(&app.join("src/viewer"), "host");
    check_module(&app.join("src/viewer"), "quinn");

    // Let Cargo normalize target-specific tables, renamed packages and workspace inheritance.
    let crates = app.parent().unwrap();
    let lock = fs::read_to_string(crates.parent().unwrap().join("Cargo.lock")).unwrap();
    for banned in ["aws-lc-rs", "wtransport", "str0m", "rustls-pemfile"] {
        assert!(!lock.lines().any(|line| line.trim() == format!("name = \"{banned}\"")),
            "forbidden package {banned} in Cargo.lock");
    }
    let manifests: BTreeSet<_> = fs::read_dir(crates).unwrap()
        .map(|entry| entry.unwrap().path().join("Cargo.toml"))
        .filter(|path| path.is_file())
        .collect();
    let output = Command::new(env!("CARGO"))
        .current_dir(app)
        .args(["metadata", "--format-version=1", "--no-deps", "--offline", "--locked"])
        .output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let packages = metadata["packages"].as_array().unwrap();
    let expected = BTreeSet::from([
        "localdesk-cli", "localdesk-session", "localdesk-app", "localdesk-proto", "localdesk-core", "localdesk-transport",
        "localdesk-media", "localdesk-capture-linux", "localdesk-capture-windows", "localdesk-web", "localdesk-ffi",
    ]);
    let mut seen = BTreeSet::new();
    let mut checked = BTreeSet::new();
    for package in packages {
        let name = package["name"].as_str().unwrap();
        assert!(seen.insert(name), "duplicate package {name}");
        checked.insert(Path::new(package["manifest_path"].as_str().unwrap()).to_owned());
        for dep in package["dependencies"].as_array().unwrap() {
            let target = dep["name"].as_str().unwrap();
            assert!(!(matches!(name,"localdesk-app" | "localdesk-cli") && target=="localdesk-web"), "forbidden dependency {name} -> {target}");
            assert_ne!(target, "localdesk-ffi", "forbidden reverse dependency {name} -> {target}");
            if name == "localdesk-ffi" {
                assert!(matches!(target,
                    "localdesk-proto" | "localdesk-core" | "localdesk-transport" | "localdesk-session"
                    | "anyhow" | "bytes" | "tokio" | "tracing" | "uniffi"),
                    "forbidden dependency {name} -> {target}");
                if target == "uniffi" {
                    assert_eq!(dep["uses_default_features"], false, "UniFFI default features must be disabled");
                    assert_eq!(dep["features"], serde_json::json!(["macro-scaffolding"]));
                }
                continue;
            }
            if name == "localdesk-cli" {
                let permitted = match target {
                    "localdesk-core" | "localdesk-proto" | "localdesk-transport" | "localdesk-session"
                    | "anyhow" | "clap" | "serde" | "serde_json" | "tokio" | "tracing" | "tracing-subscriber" => true,
                    "localdesk-media" => dep["optional"] == true,
                    _ => false,
                };
                assert!(permitted, "forbidden dependency {name} -> {target}");
                continue;
            }
            if name == "localdesk-session" {
                assert!(matches!(target, "localdesk-proto" | "localdesk-core" | "localdesk-transport"
                    | "anyhow" | "bytes" | "tokio" | "tracing"), "forbidden dependency {name} -> {target}");
                continue;
            }
            if name == "localdesk-web" {
                let permitted = matches!(target,
                    "localdesk-proto" | "localdesk-core" | "localdesk-transport" | "localdesk-session"
                    | "anyhow" | "base64" | "bytes" | "clap" | "rand" | "serde" | "serde_json"
                    | "rcgen" | "rustls" | "sha2" | "tokio-rustls"
                    | "tokio" | "tracing" | "tracing-subscriber");
                assert!(permitted, "forbidden dependency {name} -> {target}");
                continue;
            }
            if dep["kind"] == "dev" || !target.starts_with("localdesk-") {
                continue;
            }
            let allowed = match name {
                "localdesk-app" => target != name && target != "localdesk-cli" && expected.contains(target),
                "localdesk-proto" => false,
                "localdesk-core" => target == "localdesk-proto",
                _ => matches!(target, "localdesk-proto" | "localdesk-core"),
            };
            assert!(allowed, "forbidden dependency {name} -> {target}");
        }
    }
    assert_eq!(seen, expected);
    assert_eq!(checked, manifests);

    fn check_bitstream_source(dir: &Path, ffi: bool) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                check_bitstream_source(&path, ffi);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                let src = production(&fs::read_to_string(&path).unwrap());
                let tokens: Vec<_> = src.split(|ch: char| !ch.is_alphanumeric() && ch != '_')
                    .filter(|t| !t.is_empty()).collect();
                assert!(!tokens.windows(2).any(|w| w == ["fn", "scan_annex_b"]),
                    "duplicate scan_annex_b in {}", path.display());
                if ffi {
                    assert!(!tokens.contains(&"unsafe"), "handwritten unsafe in {}", path.display());
                }
            }
        }
    }
    check_bitstream_source(&crates.join("localdesk-web/src"), false);
    check_bitstream_source(&crates.join("localdesk-ffi/src"), true);
    let config = fs::read_to_string(crates.parent().unwrap().join(".cargo/config.toml")).unwrap();
    let flags = config.lines().map(|line| line.split('#').next().unwrap().trim())
        .skip_while(|line| *line != "[target.aarch64-linux-android]").skip(1)
        .take_while(|line| !line.starts_with('[')).collect::<String>();
    for key in ["max-page-size", "common-page-size"] {
        let flag = format!(r#""link-arg=-Wl,-z,{key}=16384""#);
        assert!(flags.contains("rustflags") && flags.contains(&flag), "Android target missing {flag}");
    }


}

#[test]
fn session_phase_transitions_never_expose_torn_connected_or_reconnecting_state() {
    use super::shared::SessionUiSnapshot::*;
    let ui = ViewerUiShared::new(String::new(), String::new());
    let connect = |tx| ui.enter_connected(tx, "host".into(), "encoder".into(), None);
    let rejected = || {
        assert_eq!(ui.set_host_locked(true), None);
        assert!(!ui.set_input_block_reason(Some("late".into())));
        assert!(!ui.send_control_msg(ControlMsg::SetStreaming { paused: true }));
    };
    let clean = Connected {
        host_locked: false,
        input_block_reason: None,
    };
    ui.update_reconnect_banner("stale");
    assert_eq!(ui.session_snapshot(), Connecting);
    rejected();
    let (tx, mut rx) = ControlTx::channel();
    assert!(connect(tx));
    ui.update_reconnect_banner("stale");
    assert_eq!(ui.session_snapshot(), clean);
    assert!(ui.send_control_msg(ControlMsg::SetStreaming { paused: false }));
    assert_eq!(
        rx.try_recv().unwrap(),
        input::QueuedControl::Single(ControlMsg::SetStreaming { paused: false })
    );
    assert_eq!(ui.set_host_locked(true), Some(true));
    assert_eq!(ui.set_host_locked(true), Some(false));
    assert!(ui.set_input_block_reason(Some("uipi".into())));
    assert_eq!(
        ui.session_snapshot(),
        Connected {
            host_locked: true,
            input_block_reason: Some("uipi".into()),
        }
    );
    ui.enter_reconnecting("RECONNECTING #1");
    rejected();
    assert!(rx.is_closed());
    assert_eq!(
        ui.session_snapshot(),
        Reconnecting {
            banner: "RECONNECTING #1".into()
        }
    );
    ui.update_reconnect_banner("RECONNECTING #2");
    assert_eq!(
        ui.session_snapshot(),
        Reconnecting {
            banner: "RECONNECTING #2".into()
        }
    );
    let (tx, rx) = ControlTx::channel();
    assert!(connect(tx));
    assert_eq!(ui.session_snapshot(), clean);
    ui.mark_closed();
    assert!(rx.is_closed());
    rejected();
    ui.update_reconnect_banner("late");
    ui.enter_reconnecting("late");
    assert!(!connect(ControlTx::channel().0));
    assert!(ui.is_closed());
    assert_eq!(ui.session_snapshot(), Closed);

    let ui = ViewerUiShared::new(String::new(), String::new());
    let (tx, _rx) = ControlTx::channel();
    // Rendezvous keeps both phases observable even on a single-core runner.
    std::thread::scope(|scope| {
        let (ready, sample) = std::sync::mpsc::sync_channel(0);
        let (ack, resume) = std::sync::mpsc::sync_channel(0);
        let shared = &ui;
        scope.spawn(move || {
            for i in 0..2048 {
                assert!(shared.enter_connected(tx.clone(), String::new(), String::new(), None));
                if i % 128 == 0 {
                    ready.send(true).unwrap();
                    resume.recv().unwrap();
                }
                shared.enter_reconnecting("retry");
                if i % 128 == 0 {
                    ready.send(false).unwrap();
                    resume.recv().unwrap();
                }
            }
            shared.mark_closed();
        });
        while let Ok(connected) = sample.recv() {
            assert!(!ui.is_closed());
            assert_eq!(
                ui.session_snapshot(),
                if connected {
                    clean.clone()
                } else {
                    Reconnecting {
                        banner: "retry".into(),
                    }
                }
            );
            assert_eq!(
                ui.send_control_msg(ControlMsg::SetStreaming { paused: false }),
                connected
            );
            ack.send(()).unwrap();
            for _ in 0..128 {
                let closed = ui.is_closed();
                let snap = ui.session_snapshot();
                assert!(!closed || snap == Closed);
                match snap {
                    Connected { .. } => assert_eq!(snap, clean),
                    Reconnecting { banner } => assert_eq!(banner, "retry"),
                    Closed => assert!(ui.is_closed()),
                    Connecting => panic!("regressed to Connecting"),
                }
            }
        }
    });
    assert!(ui.is_closed());
    assert_eq!(ui.session_snapshot(), Closed);
}

#[test]
fn viewport_geometry_contracts_work_without_viewer_coupling() {
    use crate::viewport::{compute_osd_rect, compute_viewport_rect, OverlayPosition};
    assert_eq!(
        compute_viewport_rect(2400, 900, 1600, 900),
        (400, 0, 1600, 900)
    );
    assert_eq!(
        compute_viewport_rect(900, 1600, 900, 600),
        (0, 500, 900, 600)
    );
    for pos in [
        OverlayPosition::Predicted(0.25, 0.5),
        OverlayPosition::Reported(25.0 / 99.0, 25.0 / 49.0),
    ] {
        assert_eq!(
            pos.cursor_rect((100, 50), (20, 10, 200, 100), (16, 12), (3, 4)),
            Rect::new(64, 52, 32, 24)
        );
    }
    assert_eq!(compute_osd_rect(3840, 2160, 960, 480), (16, 16, 960, 480));
    assert_eq!(compute_osd_rect(252, 160, 960, 480), (6, 6, 240, 120));
    assert_eq!(compute_osd_rect(0, 0, 0, 0), (0, 0, 1, 1));
}
