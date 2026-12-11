use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use localdesk_core::{LatencyStats, RawFrame};
use localdesk_media::FfmpegH264Decoder;
use localdesk_proto::{unix_now_us, ControlMsg, FrameTimestamps, PixelFormat};
use localdesk_transport::QuicClient;
use sdl2::event::Event;
use sdl2::keyboard::Keycode;
use sdl2::pixels::PixelFormatEnum;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

#[derive(Debug, Clone)]
pub struct ViewerOptions {
    pub addr: SocketAddr,
    pub fingerprint: String,
    pub token: String,
    pub headless_frames: Option<usize>,
    pub encoder_label: String,
}

pub async fn run_viewer(opts: ViewerOptions) -> Result<()> {
    let (session, welcome) = QuicClient::connect(
        opts.addr,
        &opts.fingerprint,
        &opts.token,
        "localdesk-viewer",
    )
    .await
    .context("connect to LocalDesk host")?;

    let (host_name, stream_w, stream_h) = match welcome {
        ControlMsg::Welcome {
            host_name,
            width,
            height,
            ..
        } => (host_name, width, height),
        other => bail!("unexpected welcome message: {other:?}"),
    };

    info!(%host_name, stream_w, stream_h, "connected to host");

    let latest: Arc<(Mutex<Option<(RawFrame, FrameTimestamps)>>, Condvar)> =
        Arc::new((Mutex::new(None), Condvar::new()));
    let closed = Arc::new(AtomicBool::new(false));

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
    let ctrl_recv_task = tokio::spawn(async move {
        while let Ok(_msg) = control_rx.recv_control().await {}
        closed_ctrl_rx.store(true, Ordering::Release);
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
            opts.encoder_label.clone(),
            Arc::clone(&latest),
            Arc::clone(&closed),
        )
        .await
    } else {
        tokio::task::spawn_blocking(move || {
            run_sdl_loop(
                &host_name,
                stream_w,
                stream_h,
                &opts.encoder_label,
                latest,
                closed,
                ctrl_out_tx,
            )
        })
        .await
        .context("join SDL2 viewer thread")?
    };

    conn.close(0u32.into(), b"viewer closed");
    decode_task.abort();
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
                stats.push_timestamps(ts);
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
    latest: Arc<(Mutex<Option<(RawFrame, FrameTimestamps)>>, Condvar)>,
    closed: Arc<AtomicBool>,
    ctrl_tx: mpsc::UnboundedSender<ControlMsg>,
) -> Result<()> {
    let sdl = sdl2::init().map_err(|e| anyhow!("sdl2::init: {e}"))?;
    let _ = sdl2::hint::set("SDL_HINT_RENDER_SCALE_QUALITY", "best");
    let video = sdl.video().map_err(|e| anyhow!("sdl2 video: {e}"))?;

    let (win_w, win_h) = fit_window_size(initial_w, initial_h, 1280, 720);
    let window = video
        .window(&format!("LocalDesk | {host_name} ({initial_w}x{initial_h})"), win_w, win_h)
        .position_centered()
        .resizable()
        .build()
        .context("create SDL2 window")?;

    let mut canvas = window
        .into_canvas()
        .accelerated()
        .build()
        .context("create SDL2 accelerated canvas")?;
    let texture_creator = canvas.texture_creator();

    let mut tex_w = initial_w.max(16);
    let mut tex_h = initial_h.max(16);
    let mut tex_format = PixelFormat::I420;
    let mut texture = texture_creator
        .create_texture_streaming(PixelFormatEnum::IYUV, tex_w, tex_h)
        .context("create SDL2 IYUV streaming texture")?;

    let mut event_pump = sdl.event_pump().map_err(|e| anyhow!("sdl2 event_pump: {e}"))?;
    let mut stats = LatencyStats::new(120);
    let mut last_hud = Instant::now();
    let mut one_to_one = false;

    'main: loop {
        if closed.load(Ordering::Acquire) {
            break;
        }

        for event in event_pump.poll_iter() {
            match event {
                Event::Quit { .. }
                | Event::KeyDown {
                    keycode: Some(Keycode::Escape),
                    ..
                } => break 'main,
                Event::KeyDown {
                    keycode: Some(Keycode::K),
                    repeat: false,
                    ..
                } => {
                    let _ = ctrl_tx.send(ControlMsg::RequestKeyframe {
                        reason: "user key K".to_string(),
                    });
                }
                Event::KeyDown {
                    keycode: Some(Keycode::Num1),
                    repeat: false,
                    ..
                } => {
                    one_to_one = !one_to_one;
                    let (target_w, target_h) = if one_to_one {
                        (tex_w, tex_h)
                    } else {
                        fit_window_size(tex_w, tex_h, 1280, 720)
                    };
                    let _ = canvas.window_mut().set_size(target_w, target_h);
                }
                _ => {}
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
            if frame.width != tex_w || frame.height != tex_h || frame.format != tex_format {
                tex_w = frame.width;
                tex_h = frame.height;
                tex_format = frame.format;
                let sdl_fmt = match tex_format {
                    PixelFormat::Bgra => PixelFormatEnum::BGRA32,
                    _ => PixelFormatEnum::IYUV,
                };
                texture = texture_creator
                    .create_texture_streaming(sdl_fmt, tex_w, tex_h)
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
                canvas.clear();
                canvas
                    .copy(&texture, None, None)
                    .map_err(|e| anyhow!("SDL2 canvas copy failed: {e}"))?;
                canvas.present();

                ts.present_us = unix_now_us();
                stats.push_timestamps(ts);
            }
        }

        if last_hud.elapsed() >= Duration::from_millis(500) {
            if let Some(r) = stats.report() {
                let scale_mode = if one_to_one { "1:1" } else { "Fit" };
                let title = format!(
                    "LocalDesk | {host_name} ({tex_w}x{tex_h}) [{encoder_label} {scale_mode}] | {:.1} fps | enc {:.1}/{:.1}ms net {:.1}/{:.1}ms dec {:.1}/{:.1}ms tot {:.1}/{:.1}ms [1=1:1 K=Keyframe]",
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

    Ok(())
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
