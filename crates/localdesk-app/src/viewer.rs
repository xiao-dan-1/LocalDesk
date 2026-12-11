use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use localdesk_core::{ClockOffsetEstimator, LatencyStats, RawFrame};
use localdesk_media::FfmpegH264Decoder;
use localdesk_proto::keymap::{hid_to_evdev, HID_KEY_RIGHT_CTRL};
use localdesk_proto::{
    unix_now_us, ChromaFormat, ClipboardGuard, ControlMsg, FrameTimestamps, InputEvent,
    InputStateTracker, MouseButton, PixelFormat,
};
use localdesk_transport::{default_config_dir, KnownHostEntry, KnownHosts, QuicClient};
use sdl2::event::{Event, WindowEvent};
use sdl2::keyboard::{Keycode, Mod};
use sdl2::mouse::{MouseButton as SdlMouseButton, MouseWheelDirection};
use sdl2::pixels::PixelFormatEnum;
use sdl2::rect::Rect;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

const MOUSE_COALESCE_INTERVAL: Duration = Duration::from_millis(8);
const DOUBLE_TAP_WINDOW: Duration = Duration::from_millis(400);

#[derive(Debug, Clone)]
pub struct ViewerOptions {
    pub addr: SocketAddr,
    pub fingerprint: Option<String>,
    pub token: Option<String>,
    pub tofu: bool,
    pub persist_known_host: bool,
    pub headless_frames: Option<usize>,
    pub encoder_label: String,
    pub enable_input: bool,
}

pub async fn run_viewer(opts: ViewerOptions) -> Result<()> {
    let mut known_hosts = if opts.persist_known_host {
        default_config_dir()
            .map(|dir| KnownHosts::load(dir.join("known_hosts")))
            .transpose()?
    } else {
        None
    };

    let saved_entry = known_hosts
        .as_ref()
        .and_then(|kh| kh.get(&opts.addr))
        .cloned();

    let (session, welcome) = if let Some(ref explicit_fp) = opts.fingerprint {
        let normalized_fp = explicit_fp.replace(':', "").to_ascii_lowercase();
        if let Some(ref saved) = saved_entry {
            if saved.fingerprint != normalized_fp {
                let kh_path = known_hosts
                    .as_ref()
                    .map(|kh| kh.path().display().to_string())
                    .unwrap_or_else(|| "known_hosts".to_string());
                bail!(
                    "fingerprint mismatch for {} (saved {}, provided {}); remove stale entry from {} if the host identity intentionally changed",
                    opts.addr,
                    saved.fingerprint,
                    normalized_fp,
                    kh_path
                );
            }
        }
        let token = opts
            .token
            .clone()
            .or_else(|| saved_entry.as_ref().map(|e| e.token.clone()))
            .ok_or_else(|| anyhow!("missing --token for {}", opts.addr))?;
        let res = QuicClient::connect(opts.addr, &normalized_fp, &token, "localdesk-viewer")
            .await
            .context("connect to LocalDesk host")?;
        if let Some(ref mut kh) = known_hosts {
            kh.upsert(
                opts.addr,
                KnownHostEntry {
                    fingerprint: normalized_fp,
                    token,
                },
            );
            kh.save()?;
        }
        res
    } else if let Some(saved) = saved_entry {
        let token = opts.token.clone().unwrap_or_else(|| saved.token.clone());
        info!(addr = %opts.addr, fingerprint = %saved.fingerprint, "reusing pinned known_hosts identity");
        let res =
            QuicClient::connect(opts.addr, &saved.fingerprint, &token, "localdesk-viewer")
                .await
                .context("connect to known LocalDesk host")?;
        if opts.token.is_some() && token != saved.token {
            if let Some(ref mut kh) = known_hosts {
                kh.upsert(
                    opts.addr,
                    KnownHostEntry {
                        fingerprint: saved.fingerprint,
                        token,
                    },
                );
                kh.save()?;
            }
        }
        res
    } else if opts.tofu {
        let token = opts
            .token
            .clone()
            .ok_or_else(|| anyhow!("--tofu requires --token <PAIRING_TOKEN> on first connect"))?;
        let (sess, welcome, pinned_fp) =
            QuicClient::connect_tofu(opts.addr, &token, "localdesk-viewer")
                .await
                .context("TOFU connect to LocalDesk host")?;
        info!(addr = %opts.addr, fingerprint = %pinned_fp, "TOFU pinned new host certificate");
        if let Some(ref mut kh) = known_hosts {
            kh.upsert(
                opts.addr,
                KnownHostEntry {
                    fingerprint: pinned_fp,
                    token,
                },
            );
            kh.save()?;
            info!(path = %kh.path().display(), "saved host to known_hosts");
        }
        (sess, welcome)
    } else {
        bail!(
            "unknown host {}: pass --tofu --token <TOKEN> for first connect, or --fingerprint <SHA256> --token <TOKEN>",
            opts.addr
        );
    };

    let (host_name, stream_w, stream_h, encoder_label) = match welcome {
        ControlMsg::Welcome {
            host_name,
            width,
            height,
            encoder_name,
            chroma,
            ..
        } => {
            let chroma_tag = match chroma {
                ChromaFormat::Yuv420 => "4:2:0",
                ChromaFormat::Yuv444 => "4:4:4",
            };
            let label = if encoder_name.is_empty() {
                opts.encoder_label.clone()
            } else {
                format!("{encoder_name} {chroma_tag}")
            };
            (host_name, width, height, label)
        }
        other => bail!("unexpected welcome message: {other:?}"),
    };

    info!(%host_name, stream_w, stream_h, %encoder_label, "connected to host");

    let latest: Arc<(Mutex<Option<(RawFrame, FrameTimestamps)>>, Condvar)> =
        Arc::new((Mutex::new(None), Condvar::new()));
    let closed = Arc::new(AtomicBool::new(false));
    let clock_offset_us = Arc::new(AtomicI64::new(0));
    let incoming_clip: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    let mut control_tx = session.control_tx;
    let mut control_rx = session.control_rx;
    let video_rx = session.video;
    let conn = session.conn;

    let (ctrl_out_tx, mut ctrl_out_rx) = mpsc::unbounded_channel::<ControlMsg>();

    let closed_ctrl_tx = Arc::clone(&closed);
    let ctrl_send_task = tokio::spawn(async move {
        while let Some(msg) = ctrl_out_rx.recv().await {
            if control_tx.send_control(&msg).await.is_err() {
                closed_ctrl_tx.store(true, Ordering::Release);
                break;
            }
        }
    });

    let closed_ctrl_rx = Arc::clone(&closed);
    let offset_ctrl_rx = Arc::clone(&clock_offset_us);
    let clip_ctrl_rx = Arc::clone(&incoming_clip);
    let ctrl_recv_task = tokio::spawn(async move {
        let mut estimator = ClockOffsetEstimator::new(16);
        while let Ok(msg) = control_rx.recv_control().await {
            match msg {
                ControlMsg::Pong { client_us, host_us } => {
                    let t3 = unix_now_us();
                    let (best_offset, best_rtt) = estimator.record_pong(client_us, host_us, t3);
                    offset_ctrl_rx.store(best_offset, Ordering::Release);
                    debug!(best_offset_us = best_offset, best_rtt_us = best_rtt, "updated clock offset");
                }
                ControlMsg::ClipboardText(text) => {
                    if let Ok(mut guard) = clip_ctrl_rx.lock() {
                        *guard = Some(text);
                    }
                }
                _ => {}
            }
        }
        closed_ctrl_rx.store(true, Ordering::Release);
    });

    let ping_ctrl_tx = ctrl_out_tx.clone();
    let ping_closed = Arc::clone(&closed);
    let ping_task = tokio::spawn(async move {
        // Send 3 fast initial probes so HUD/headless clock offset converges within ~200ms.
        for i in 0..3u8 {
            if ping_closed.load(Ordering::Acquire) {
                return;
            }
            if ping_ctrl_tx
                .send(ControlMsg::Ping {
                    client_us: unix_now_us(),
                })
                .is_err()
            {
                return;
            }
            if i < 2 {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        interval.tick().await;
        while !ping_closed.load(Ordering::Acquire) {
            interval.tick().await;
            if ping_ctrl_tx
                .send(ControlMsg::Ping {
                    client_us: unix_now_us(),
                })
                .is_err()
            {
                break;
            }
        }
    });

    let latest_rx = Arc::clone(&latest);
    let closed_rx = Arc::clone(&closed);
    let ctrl_pli = ctrl_out_tx.clone();
    let decode_task = tokio::spawn(async move {
        let mut decoder = match FfmpegH264Decoder::new() {
            Ok(d) => d,
            Err(err) => {
                warn!(error = %err, "failed to create H.264 decoder");
                closed_rx.store(true, Ordering::Release);
                return;
            }
        };

        loop {
            let pkt = match video_rx.recv_video_frame().await {
                Ok(p) => p,
                Err(err) => {
                    debug!(error = %err, "video receive loop ended");
                    break;
                }
            };

            match decoder.decode_with_timestamps(&pkt) {
                Ok((frame, ts)) => {
                    let (lock, cvar) = &*latest_rx;
                    if let Ok(mut guard) = lock.lock() {
                        *guard = Some((frame, ts));
                        cvar.notify_one();
                    }
                }
                Err(err) => {
                    warn!(seq = pkt.header.seq, error = %err, "H.264 decode failed; requesting keyframe");
                    let _ = ctrl_pli.send(ControlMsg::RequestKeyframe {
                        reason: "decoder error".to_string(),
                    });
                }
            }
        }

        closed_rx.store(true, Ordering::Release);
        let (_, cvar) = &*latest_rx;
        cvar.notify_all();
    });

    let ui_result = if let Some(target_frames) = opts.headless_frames {
        run_headless_loop(
            target_frames,
            host_name.clone(),
            stream_w,
            stream_h,
            encoder_label.clone(),
            Arc::clone(&latest),
            Arc::clone(&closed),
            Arc::clone(&clock_offset_us),
        )
        .await
    } else {
        let enable_input = opts.enable_input;
        let offset_sdl = Arc::clone(&clock_offset_us);
        let clip_sdl = Arc::clone(&incoming_clip);
        tokio::task::spawn_blocking(move || {
            run_sdl_loop(
                &host_name,
                stream_w,
                stream_h,
                &encoder_label,
                enable_input,
                latest,
                closed,
                ctrl_out_tx,
                offset_sdl,
                clip_sdl,
            )
        })
        .await
        .context("join SDL2 viewer thread")?
    };

    conn.close(0u32.into(), b"viewer closed");
    decode_task.abort();
    ping_task.abort();
    ctrl_send_task.abort();
    ctrl_recv_task.abort();

    ui_result
}

async fn run_headless_loop(
    target_frames: usize,
    host_name: String,
    stream_w: u32,
    stream_h: u32,
    encoder_label: String,
    latest: Arc<(Mutex<Option<(RawFrame, FrameTimestamps)>>, Condvar)>,
    closed: Arc<AtomicBool>,
    clock_offset_us: Arc<AtomicI64>,
) -> Result<()> {
    tokio::task::spawn_blocking(move || {
        let mut stats = LatencyStats::new(target_frames.max(120));
        let mut count = 0usize;
        let deadline = Instant::now() + Duration::from_secs(15);

        while count < target_frames {
            if Instant::now() > deadline {
                bail!("headless loopback timed out after receiving {count}/{target_frames} frames");
            }
            let (lock, cvar) = &*latest;
            let mut guard = lock
                .lock()
                .map_err(|_| anyhow!("viewer frame mutex poisoned"))?;
            if guard.is_none() && !closed.load(Ordering::Acquire) {
                let (next_guard, _) = cvar
                    .wait_timeout(guard, Duration::from_millis(50))
                    .map_err(|_| anyhow!("viewer frame mutex poisoned"))?;
                guard = next_guard;
            }
            if let Some((_frame, mut ts)) = guard.take() {
                ts.present_us = unix_now_us();
                let offset = clock_offset_us.load(Ordering::Acquire);
                stats.push_timestamps_with_offset(ts, offset);
                count += 1;
            } else if closed.load(Ordering::Acquire) {
                break;
            }
        }

        if count < target_frames {
            bail!("stream closed early after {count}/{target_frames} frames");
        }

        let report = stats
            .report()
            .ok_or_else(|| anyhow!("no latency samples collected"))?;
        println!(
            "HEADLESS_OK host={host_name} encoder={encoder_label} res={stream_w}x{stream_h} frames={} fps={:.1} enc_p50={:.2}ms enc_p95={:.2}ms net_p50={:.2}ms net_p95={:.2}ms dec_p50={:.2}ms dec_p95={:.2}ms total_p50={:.2}ms total_p95={:.2}ms",
            report.sample_count,
            report.fps,
            report.encode.p50_ms,
            report.encode.p95_ms,
            report.net.p50_ms,
            report.net.p95_ms,
            report.decode.p50_ms,
            report.decode.p95_ms,
            report.total.p50_ms,
            report.total.p95_ms
        );
        Ok(())
    })
    .await
    .context("join headless verification task")?
}

fn run_sdl_loop(
    host_name: &str,
    initial_w: u32,
    initial_h: u32,
    encoder_label: &str,
    enable_input: bool,
    latest: Arc<(Mutex<Option<(RawFrame, FrameTimestamps)>>, Condvar)>,
    closed: Arc<AtomicBool>,
    ctrl_tx: mpsc::UnboundedSender<ControlMsg>,
    clock_offset_us: Arc<AtomicI64>,
    incoming_clip: Arc<Mutex<Option<String>>>,
) -> Result<()> {
    let sdl = sdl2::init().map_err(|e| anyhow!("sdl2::init: {e}"))?;
    let _ = sdl2::hint::set("SDL_RENDER_SCALE_QUALITY", "2");
    let _ = sdl2::hint::set("SDL_IME_SHOW_UI", "0");
    #[cfg(target_os = "windows")]
    let _ = sdl2::hint::set("SDL_RENDER_DRIVER", "direct3d11");
    let video = sdl.video().map_err(|e| anyhow!("sdl2 video: {e}"))?;
    if enable_input {
        video.text_input().stop();
    }

    let (win_w, win_h) = fit_window_size(initial_w, initial_h, 1280, 720);
    let window = video
        .window(&format!("LocalDesk | {host_name} ({initial_w}x{initial_h})"), win_w, win_h)
        .position_centered()
        .resizable()
        .allow_highdpi()
        .build()
        .context("create SDL2 window")?;

    let mut canvas = window
        .into_canvas()
        .accelerated()
        .build()
        .context("create SDL2 accelerated canvas")?;
    let texture_creator = canvas.texture_creator();

    let mut stream_w = initial_w.max(16);
    let mut stream_h = initial_h.max(16);
    let mut tex_w = stream_w;
    let mut tex_h = stream_h;
    let mut tex_format = PixelFormat::I420;
    let mut texture = texture_creator
        .create_texture_streaming(PixelFormatEnum::IYUV, tex_w, tex_h)
        .context("create SDL2 IYUV streaming texture")?;
    let mut last_frame: Option<RawFrame> = None;
    let mut needs_redraw = false;

    let mut event_pump = sdl.event_pump().map_err(|e| anyhow!("sdl2 event_pump: {e}"))?;
    let mut stats = LatencyStats::new(120);
    let mut last_hud = Instant::now();
    let mut one_to_one = false;
    let mut grabbed = false;
    let mut last_rctrl_tap: Option<Instant> = None;
    let mut tracker = InputStateTracker::new();
    let mut coalescer = MouseCoalescer::new(MOUSE_COALESCE_INTERVAL);
    let mut clip_guard = ClipboardGuard::new();
    let mut last_local_clip: Option<String> = video.clipboard().clipboard_text().ok();
    let mut last_clip_poll = Instant::now();
    let mut window_focused = true;

    'main: loop {
        if closed.load(Ordering::Acquire) {
            break;
        }

        for event in event_pump.poll_iter() {
            let now = Instant::now();
            let (cur_win_w, cur_win_h) = canvas.window().size();
            let vp_win = compute_viewport_rect(cur_win_w, cur_win_h, stream_w, stream_h);

            match event {
                Event::Quit { .. } => break 'main,
                Event::Window { win_event, .. } => match win_event {
                    WindowEvent::FocusGained => {
                        window_focused = true;
                        if enable_input {
                            video.text_input().stop();
                            sync_local_clipboard_to_host(
                                &video,
                                &ctrl_tx,
                                &mut clip_guard,
                                &mut last_local_clip,
                            );
                        }
                    }
                    WindowEvent::Resized(..)
                    | WindowEvent::SizeChanged(..)
                    | WindowEvent::Exposed => {
                        needs_redraw = true;
                    }
                    WindowEvent::FocusLost | WindowEvent::Minimized | WindowEvent::Hidden => {
                        window_focused = false;
                        last_rctrl_tap = None;
                        if grabbed {
                            grabbed = false;
                            canvas.window_mut().set_keyboard_grab(false);
                        }
                        if enable_input {
                            emit_release_all(&ctrl_tx, &mut tracker);
                        }
                    }
                    _ => {}
                },
                Event::KeyDown {
                    keycode,
                    scancode,
                    keymod,
                    repeat,
                    ..
                } => {
                    if !enable_input {
                        match keycode {
                            Some(Keycode::Escape) => break 'main,
                            Some(Keycode::K) if !repeat => {
                                let _ = ctrl_tx.send(ControlMsg::RequestKeyframe {
                                    reason: "user key K".to_string(),
                                });
                            }
                            Some(Keycode::Num1) if !repeat => {
                                toggle_one_to_one(&mut canvas, &mut one_to_one, stream_w, stream_h);
                                needs_redraw = true;
                            }
                            _ => {}
                        }
                        continue;
                    }

                    if !grabbed
                        && !repeat
                        && keymod.intersects(Mod::LCTRLMOD | Mod::RCTRLMOD)
                        && keymod.intersects(Mod::LSHIFTMOD | Mod::RSHIFTMOD)
                    {
                        match keycode {
                            Some(Keycode::K) => {
                                emit_release_all(&ctrl_tx, &mut tracker);
                                let _ = ctrl_tx.send(ControlMsg::RequestKeyframe {
                                    reason: "user Ctrl+Shift+K".to_string(),
                                });
                                continue;
                            }
                            Some(Keycode::Num1) => {
                                emit_release_all(&ctrl_tx, &mut tracker);
                                toggle_one_to_one(&mut canvas, &mut one_to_one, stream_w, stream_h);
                                needs_redraw = true;
                                continue;
                            }
                            _ => {}
                        }
                    }

                    let Some(sc) = scancode else { continue };
                    let hid = sc as i32 as u32;
                    if !repeat {
                        if hid == HID_KEY_RIGHT_CTRL {
                            if last_rctrl_tap.is_some_and(|t| t.elapsed() <= DOUBLE_TAP_WINDOW) {
                                last_rctrl_tap = None;
                                grabbed = !grabbed;
                                canvas.window_mut().set_keyboard_grab(grabbed);
                                emit_release_all(&ctrl_tx, &mut tracker);
                                continue;
                            }
                            last_rctrl_tap = Some(now);
                        } else {
                            last_rctrl_tap = None;
                        }

                        if hid_to_evdev(hid).is_some() {
                            emit_input(
                                &ctrl_tx,
                                &mut tracker,
                                InputEvent::Key {
                                    scancode: hid,
                                    pressed: true,
                                },
                            );
                        }
                    }
                }
                Event::KeyUp { scancode, .. } => {
                    if !enable_input {
                        continue;
                    }
                    let Some(sc) = scancode else { continue };
                    let hid = sc as i32 as u32;
                    if hid_to_evdev(hid).is_some() {
                        emit_input(
                            &ctrl_tx,
                            &mut tracker,
                            InputEvent::Key {
                                scancode: hid,
                                pressed: false,
                            },
                        );
                    }
                }
                Event::MouseMotion { x, y, .. } if enable_input => {
                    if let Some((nx, ny)) = window_pos_to_normalized(x, y, vp_win) {
                        if let Some(ev) = coalescer.push_move(nx, ny, now) {
                            emit_input(&ctrl_tx, &mut tracker, ev);
                        }
                    }
                }
                Event::MouseButtonDown {
                    mouse_btn, x, y, ..
                } if enable_input => {
                    if let Some(btn) = sdl_mouse_button(mouse_btn) {
                        if let Some((nx, ny)) = window_pos_to_normalized(x, y, vp_win) {
                            let _ = coalescer.flush_pending(now);
                            emit_input(
                                &ctrl_tx,
                                &mut tracker,
                                InputEvent::MouseMoveAbs { x: nx, y: ny },
                            );
                            emit_input(
                                &ctrl_tx,
                                &mut tracker,
                                InputEvent::MouseButton {
                                    button: btn,
                                    pressed: true,
                                },
                            );
                        }
                    }
                }
                Event::MouseButtonUp {
                    mouse_btn, x, y, ..
                } if enable_input => {
                    if let Some(btn) = sdl_mouse_button(mouse_btn) {
                        if let Some((nx, ny)) = window_pos_to_normalized(x, y, vp_win) {
                            let _ = coalescer.flush_pending(now);
                            emit_input(
                                &ctrl_tx,
                                &mut tracker,
                                InputEvent::MouseMoveAbs { x: nx, y: ny },
                            );
                        }
                        emit_input(
                            &ctrl_tx,
                            &mut tracker,
                            InputEvent::MouseButton {
                                button: btn,
                                pressed: false,
                            },
                        );
                    }
                }
                Event::MouseWheel {
                    x, y, direction, ..
                } if enable_input => {
                    if let Some(ev) = coalescer.flush_pending(now) {
                        emit_input(&ctrl_tx, &mut tracker, ev);
                    }
                    let (dx, dy) = match direction {
                        MouseWheelDirection::Flipped => (-x, -y),
                        _ => (x, y),
                    };
                    if dx != 0 || dy != 0 {
                        emit_input(&ctrl_tx, &mut tracker, InputEvent::MouseWheel { dx, dy });
                    }
                }
                Event::ClipboardUpdate { .. } if enable_input => {
                    sync_local_clipboard_to_host(
                        &video,
                        &ctrl_tx,
                        &mut clip_guard,
                        &mut last_local_clip,
                    );
                }
                _ => {}
            }
        }

        if enable_input {
            if let Some(ev) = coalescer.poll_due(Instant::now()) {
                emit_input(&ctrl_tx, &mut tracker, ev);
            }
            if let Some(remote_text) = incoming_clip.lock().ok().and_then(|mut g| g.take()) {
                if let Some(clean_text) = clip_guard.accept_remote(&remote_text) {
                    if video.clipboard().set_clipboard_text(&clean_text).is_ok() {
                        last_local_clip = Some(clean_text);
                    }
                }
            }
            if window_focused && last_clip_poll.elapsed() >= Duration::from_millis(250) {
                sync_local_clipboard_to_host(
                    &video,
                    &ctrl_tx,
                    &mut clip_guard,
                    &mut last_local_clip,
                );
                last_clip_poll = Instant::now();
            }
        }

        let maybe_frame = {
            let (lock, cvar) = &*latest;
            let mut guard = lock
                .lock()
                .map_err(|_| anyhow!("viewer frame mutex poisoned"))?;
            if guard.is_none() {
                let (next_guard, _) = cvar
                    .wait_timeout(guard, Duration::from_millis(16))
                    .map_err(|_| anyhow!("viewer frame mutex poisoned"))?;
                guard = next_guard;
            }
            guard.take()
        };

        if let Some((frame, mut ts)) = maybe_frame {
            stream_w = frame.width;
            stream_h = frame.height;
            let uploaded = present_frame(
                &mut canvas,
                &texture_creator,
                &mut texture,
                &mut tex_w,
                &mut tex_h,
                &mut tex_format,
                &frame,
            )?;
            last_frame = Some(frame);
            needs_redraw = false;
            if uploaded {
                ts.present_us = unix_now_us();
                let offset = clock_offset_us.load(Ordering::Acquire);
                stats.push_timestamps_with_offset(ts, offset);
            }
        } else if needs_redraw {
            needs_redraw = false;
            if let Some(ref frame) = last_frame {
                let _ = present_frame(
                    &mut canvas,
                    &texture_creator,
                    &mut texture,
                    &mut tex_w,
                    &mut tex_h,
                    &mut tex_format,
                    frame,
                )?;
            }
        }

        if last_hud.elapsed() >= Duration::from_millis(500) {
            if let Some(r) = stats.report() {
                let scale_mode = if one_to_one { "1:1" } else { "Fit" };
                let input_hint = match (enable_input, grabbed) {
                    (false, _) => "1=1:1 K=Keyframe",
                    (true, false) => "2xRCtrl=Grab C+S+1=1:1",
                    (true, true) => "GRABBED (2xRCtrl=Release)",
                };
                let title = format!(
                    "LocalDesk | {host_name} ({stream_w}x{stream_h}) [{encoder_label} {scale_mode}] | {:.1} fps | enc {:.1}/{:.1}ms net {:.1}/{:.1}ms dec {:.1}/{:.1}ms tot {:.1}/{:.1}ms [{input_hint}]",
                    r.fps,
                    r.encode.p50_ms,
                    r.encode.p95_ms,
                    r.net.p50_ms,
                    r.net.p95_ms,
                    r.decode.p50_ms,
                    r.decode.p95_ms,
                    r.total.p50_ms,
                    r.total.p95_ms
                );
                let _ = canvas.window_mut().set_title(&title);
            }
            last_hud = Instant::now();
        }
    }

    if enable_input {
        if grabbed {
            canvas.window_mut().set_keyboard_grab(false);
        }
        emit_release_all(&ctrl_tx, &mut tracker);
    }

    Ok(())
}

fn present_frame<'a>(
    canvas: &mut sdl2::render::Canvas<sdl2::video::Window>,
    texture_creator: &'a sdl2::render::TextureCreator<sdl2::video::WindowContext>,
    texture: &mut sdl2::render::Texture<'a>,
    tex_w: &mut u32,
    tex_h: &mut u32,
    tex_format: &mut PixelFormat,
    frame: &RawFrame,
) -> Result<bool> {
    if frame.width != *tex_w || frame.height != *tex_h || frame.format != *tex_format {
        *tex_w = frame.width.max(1);
        *tex_h = frame.height.max(1);
        *tex_format = frame.format;
        let sdl_fmt = match *tex_format {
            PixelFormat::Bgra => PixelFormatEnum::BGRA32,
            _ => PixelFormatEnum::IYUV,
        };
        *texture = texture_creator
            .create_texture_streaming(sdl_fmt, *tex_w, *tex_h)
            .context("recreate SDL2 streaming texture")?;
    }

    let uploaded = match frame.format {
        PixelFormat::Bgra => {
            let needed = (frame.stride as usize).saturating_mul(frame.height as usize);
            if frame.data.len() >= needed {
                texture
                    .update(None, &frame.data[..needed], frame.stride as usize)
                    .map_err(|e| anyhow!("SDL2 update BGRA failed: {e}"))?;
                true
            } else {
                false
            }
        }
        _ => {
            let y_len = (frame.width * frame.height) as usize;
            let uv_w = (frame.width / 2) as usize;
            let uv_h = (frame.height / 2) as usize;
            let uv_len = uv_w * uv_h;
            if frame.data.len() >= y_len + 2 * uv_len {
                let y_plane = &frame.data[..y_len];
                let u_plane = &frame.data[y_len..y_len + uv_len];
                let v_plane = &frame.data[y_len + uv_len..y_len + 2 * uv_len];
                texture
                    .update_yuv(
                        None,
                        y_plane,
                        frame.width as usize,
                        u_plane,
                        uv_w,
                        v_plane,
                        uv_w,
                    )
                    .map_err(|e| anyhow!("SDL2 update_yuv failed: {e}"))?;
                true
            } else {
                false
            }
        }
    };

    if uploaded {
        let (out_w, out_h) = canvas
            .output_size()
            .unwrap_or_else(|_| canvas.window().size());
        let (vx, vy, vw, vh) = compute_viewport_rect(out_w, out_h, frame.width, frame.height);
        canvas.clear();
        canvas
            .copy(texture, None, Some(Rect::new(vx, vy, vw, vh)))
            .map_err(|e| anyhow!("SDL2 canvas copy failed: {e}"))?;
        canvas.present();
    }
    Ok(uploaded)
}

fn toggle_one_to_one(
    canvas: &mut sdl2::render::Canvas<sdl2::video::Window>,
    one_to_one: &mut bool,
    tex_w: u32,
    tex_h: u32,
) {
    *one_to_one = !*one_to_one;
    let (target_w, target_h) = if *one_to_one {
        (tex_w, tex_h)
    } else {
        fit_window_size(tex_w, tex_h, 1280, 720)
    };
    let _ = canvas.window_mut().set_size(target_w, target_h);
}

fn emit_input(
    ctrl_tx: &mpsc::UnboundedSender<ControlMsg>,
    tracker: &mut InputStateTracker,
    event: InputEvent,
) {
    tracker.apply(&event);
    let _ = ctrl_tx.send(ControlMsg::Input(event));
}

fn emit_release_all(
    ctrl_tx: &mpsc::UnboundedSender<ControlMsg>,
    tracker: &mut InputStateTracker,
) {
    let _ = tracker.release_all();
    let _ = ctrl_tx.send(ControlMsg::Input(InputEvent::ReleaseAll));
}

fn sync_local_clipboard_to_host(
    video: &sdl2::VideoSubsystem,
    ctrl_tx: &mpsc::UnboundedSender<ControlMsg>,
    clip_guard: &mut ClipboardGuard,
    last_local_clip: &mut Option<String>,
) {
    if let Ok(text) = video.clipboard().clipboard_text() {
        if last_local_clip.as_deref() != Some(text.as_str()) {
            *last_local_clip = Some(text.clone());
            if let Some(to_send) = clip_guard.should_send_local(&text) {
                let _ = ctrl_tx.send(ControlMsg::ClipboardText(to_send));
            }
        }
    }
}

fn sdl_mouse_button(btn: SdlMouseButton) -> Option<MouseButton> {
    match btn {
        SdlMouseButton::Left => Some(MouseButton::Left),
        SdlMouseButton::Right => Some(MouseButton::Right),
        SdlMouseButton::Middle => Some(MouseButton::Middle),
        SdlMouseButton::X1 => Some(MouseButton::X1),
        SdlMouseButton::X2 => Some(MouseButton::X2),
        SdlMouseButton::Unknown => None,
    }
}

/// Computes the aspect-ratio-preserving centered viewport `(x, y, w, h)` inside a window.
pub(crate) fn compute_viewport_rect(
    win_w: u32,
    win_h: u32,
    stream_w: u32,
    stream_h: u32,
) -> (i32, i32, u32, u32) {
    if win_w == 0 || win_h == 0 || stream_w == 0 || stream_h == 0 {
        return (0, 0, win_w.max(1), win_h.max(1));
    }
    let scale = (win_w as f64 / stream_w as f64).min(win_h as f64 / stream_h as f64);
    let vp_w = ((stream_w as f64 * scale).round() as u32).clamp(1, win_w);
    let vp_h = ((stream_h as f64 * scale).round() as u32).clamp(1, win_h);
    let vp_x = ((win_w - vp_w) / 2) as i32;
    let vp_y = ((win_h - vp_h) / 2) as i32;
    (vp_x, vp_y, vp_w, vp_h)
}

/// Maps window mouse coordinates `(mx, my)` into normalized `[0.0, 1.0]` stream
/// coordinates relative to the letterboxed viewport, returning `None` inside bars.
pub(crate) fn window_pos_to_normalized(
    mx: i32,
    my: i32,
    vp: (i32, i32, u32, u32),
) -> Option<(f32, f32)> {
    let (vx, vy, vw, vh) = vp;
    if vw == 0 || vh == 0 {
        return None;
    }
    if mx < vx || my < vy || mx >= vx + vw as i32 || my >= vy + vh as i32 {
        return None;
    }
    let nx = ((mx - vx) as f32 / vw as f32).clamp(0.0, 1.0);
    let ny = ((my - vy) as f32 / vh as f32).clamp(0.0, 1.0);
    Some((nx, ny))
}

/// Rate-limits absolute mouse motion events while preserving latest coordinates
/// so rapid movement bursts do not saturate the QUIC control stream.
#[derive(Debug)]
pub(crate) struct MouseCoalescer {
    min_interval: Duration,
    last_sent: Option<Instant>,
    pending: Option<(f32, f32)>,
}

impl MouseCoalescer {
    pub(crate) fn new(min_interval: Duration) -> Self {
        Self {
            min_interval,
            last_sent: None,
            pending: None,
        }
    }

    pub(crate) fn push_move(&mut self, x: f32, y: f32, now: Instant) -> Option<InputEvent> {
        let ready = self
            .last_sent
            .is_none_or(|t| now.duration_since(t) >= self.min_interval);
        if ready {
            self.pending = None;
            self.last_sent = Some(now);
            Some(InputEvent::MouseMoveAbs { x, y })
        } else {
            self.pending = Some((x, y));
            None
        }
    }

    pub(crate) fn flush_pending(&mut self, now: Instant) -> Option<InputEvent> {
        self.pending.take().map(|(x, y)| {
            self.last_sent = Some(now);
            InputEvent::MouseMoveAbs { x, y }
        })
    }

    pub(crate) fn poll_due(&mut self, now: Instant) -> Option<InputEvent> {
        if self.pending.is_some()
            && self
                .last_sent
                .is_none_or(|t| now.duration_since(t) >= self.min_interval)
        {
            self.flush_pending(now)
        } else {
            None
        }
    }
}

fn fit_window_size(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if src_w <= max_w && src_h <= max_h {
        return (src_w.max(320), src_h.max(240));
    }
    let scale_w = max_w as f64 / src_w.max(1) as f64;
    let scale_h = max_h as f64 / src_h.max(1) as f64;
    let scale = scale_w.min(scale_h);
    (
        ((src_w as f64 * scale).round() as u32).max(320),
        ((src_h as f64 * scale).round() as u32).max(240),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letterbox_viewport_centers_and_rejects_black_bars() {
        // 1920x1080 (16:9) inside a 1000x1000 square window -> 1000x563 centered at y=218.
        let vp = compute_viewport_rect(1000, 1000, 1920, 1080);
        assert_eq!(vp, (0, 218, 1000, 563));

        // Top and bottom black bars return None.
        assert_eq!(window_pos_to_normalized(500, 100, vp), None);
        assert_eq!(window_pos_to_normalized(500, 900, vp), None);

        // Top-left and center inside viewport normalize accurately.
        let tl = window_pos_to_normalized(0, 218, vp).unwrap();
        assert!((tl.0 - 0.0).abs() < 1e-4);
        assert!((tl.1 - 0.0).abs() < 1e-4);

        let mid = window_pos_to_normalized(500, 218 + 281, vp).unwrap();
        assert!((mid.0 - 0.5).abs() < 0.01);
        assert!((mid.1 - 0.5).abs() < 0.01);
    }

    #[test]
    fn mouse_coalescer_caps_rate_and_flushes_latest_on_click() {
        let mut coalescer = MouseCoalescer::new(Duration::from_millis(8));
        let t0 = Instant::now();

        assert_eq!(
            coalescer.push_move(0.1, 0.1, t0),
            Some(InputEvent::MouseMoveAbs { x: 0.1, y: 0.1 })
        );
        // Rapid burst within 8ms coalesces to latest coordinate only.
        assert_eq!(coalescer.push_move(0.2, 0.2, t0 + Duration::from_millis(2)), None);
        assert_eq!(coalescer.push_move(0.3, 0.4, t0 + Duration::from_millis(5)), None);
        assert_eq!(coalescer.poll_due(t0 + Duration::from_millis(6)), None);

        // Immediate flush before MouseButtonDown emits the final (0.3, 0.4).
        assert_eq!(
            coalescer.flush_pending(t0 + Duration::from_millis(6)),
            Some(InputEvent::MouseMoveAbs { x: 0.3, y: 0.4 })
        );
        assert_eq!(coalescer.flush_pending(t0 + Duration::from_millis(6)), None);

        // Next due poll after interval sends pending trailing move.
        assert_eq!(coalescer.push_move(0.8, 0.9, t0 + Duration::from_millis(9)), None);
        assert_eq!(
            coalescer.poll_due(t0 + Duration::from_millis(15)),
            Some(InputEvent::MouseMoveAbs { x: 0.8, y: 0.9 })
        );
    }

    #[test]
    fn scancode_discriminants_match_usb_hid() {
        use sdl2::keyboard::Scancode;
        assert_eq!(Scancode::A as i32 as u32, 0x04);
        assert_eq!(Scancode::LCtrl as i32 as u32, 0xE0);
        assert_eq!(Scancode::RCtrl as i32 as u32, HID_KEY_RIGHT_CTRL);
    }
}
