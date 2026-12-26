//! Software input-to-visible-feedback probe on a private, authenticated connection.
//! Run in its own test process with SDL_VIDEODRIVER=dummy and --nocapture.
use super::*;
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "isolated loopback, SDL_VIDEODRIVER=dummy and HEVC NVENC required"]
async fn input_pixel_echo() -> Result<()> {
    use crate::viewer::bench::{classify_center_patch, PatchColor};
    use localdesk_core::{InputInjector, ScreenCapturer, SyntheticCapturer};
    use localdesk_media::EncoderPreference;
    use localdesk_proto::InputEvent;
    use std::sync::mpsc as channel;

    // There is deliberately no portal or OS input device here. Each event
    // causes one change. A lost final update must time out, never be counted.
    struct Injector(channel::Sender<(bool, Instant)>);
    impl InputInjector for Injector {
        fn inject(&mut self, event: &InputEvent) -> Result<()> {
            let green = match event {
                InputEvent::Key { pressed, .. } => *pressed,
                InputEvent::MouseMoveAbs { x, .. } => *x > 0.5,
                _ => return Ok(()),
            };
            self.0.send((green, Instant::now()))?;
            Ok(())
        }
        fn release_all(&mut self) -> Result<()> {
            Ok(())
        }
    }
    struct Patch {
        source: SyntheticCapturer,
        events: channel::Receiver<(bool, Instant)>,
        injected: channel::Sender<Instant>,
        initial: bool,
    }
    impl ScreenCapturer for Patch {
        fn resolution(&self) -> (u32, u32) {
            self.source.resolution()
        }
        fn recycle_frame_buffer(&mut self, data: Vec<u8>) {
            self.source.recycle_frame_buffer(data);
        }
        fn next_frame(&mut self) -> Result<Option<RawFrame>> {
            let green = if std::mem::take(&mut self.initial) {
                false
            } else if let Ok((green, at)) = self.events.try_recv() {
                self.injected.send(at)?;
                green
            } else {
                return Ok(None);
            };
            let mut f = self
                .source
                .next_frame()?
                .context("missing synthetic image")?;
            let color = if green {
                [0, 255, 0, 255]
            } else {
                [255, 0, 255, 255]
            };
            let x = f.width as usize / 2 - 48;
            for row in f
                .data
                .chunks_exact_mut(f.stride as usize)
                .skip(f.height as usize / 2 - 48)
                .take(96)
            {
                row[x * 4..(x + 96) * 4].as_chunks_mut::<4>().0.fill(color);
            }
            Ok(Some(f))
        }
    }
    anyhow::ensure!(std::env::var("SDL_VIDEODRIVER").as_deref() == Ok("dummy"));
    let sdl = sdl2::init().map_err(anyhow::Error::msg)?;
    let video = sdl.video().map_err(anyhow::Error::msg)?;
    for (width, height) in [(1920, 1080), (2560, 1440)] {
        let (tx, events) = channel::channel();
        let (injected, times) = channel::channel();
        let source = SyntheticCapturer::new(width, height);
        let prepared = crate::host::prepare_host_with_capturer(
            "127.0.0.1:0".parse()?,
            Box::new(Patch {
                source,
                events,
                injected,
                initial: true,
            }),
            EncoderPreference::Auto,
            ChromaFormat::Yuv444,
            12_000,
            60,
            true,
        )?
        .with_injector(Some(Box::new(Injector(tx))));
        let addr = prepared.local_addr()?;
        let fingerprint = prepared.fingerprint().to_owned();
        let token = prepared.pairing_token().to_owned();
        let stop = Arc::new(AtomicBool::new(false));
        let host = tokio::spawn(crate::host::serve_single_session(prepared, stop.clone()));
        let (client, welcome) =
            QuicClient::connect(addr, &fingerprint, &token, "pixel-echo").await?;
        let info = parse_welcome_info(welcome, "unknown")?;
        let decoder = FfmpegH264Decoder::new_for_codec(info.host_codec)?;
        eprintln!("CODEC {height} {} {}", info.encoder_label, decoder.name());
        let shared = Arc::new(ViewerUiShared::new(info.host_name.clone(), info.encoder_label.clone()));
        let workers = spawn_session_workers(client, &info, decoder, addr, &shared, WorkerMode::Standalone);
        let mut canvas = video
            .window("echo", width, height)
            .hidden()
            .build()?
            .into_canvas()
            .software()
            .build()?;
        let creator = canvas.texture_creator();
        let mut texture = creator.create_texture_streaming(PixelFormatEnum::BGRA32, 16, 16)?;
        let (mut w, mut h, mut fmt) = (16, 16, PixelFormat::Bgra);
        let mut target = SdlTexTarget {
            creator: &creator,
            texture: &mut texture,
            tex_w: &mut w,
            tex_h: &mut h,
            tex_format: &mut fmt,
        };
        let timeout = Duration::from_secs(2);
        let result = async {
            for i in 0..=160 {
                let key = i <= 80;
                let green = i % 2 == 1;
                if i > 0 {
                    tokio::time::sleep(Duration::from_millis(if i % 40 == 1 {
                        300
                    } else {
                        i * 7 % 17
                    }))
                    .await;
                }
                let start = Instant::now();
                if i != 0 {
                    if key {
                        workers
                            .ctrl_out_tx
                            .send(ControlMsg::Input(InputEvent::Key {
                                scancode: 4,
                                pressed: green,
                            }))?;
                    } else {
                        workers
                            .ctrl_out_tx
                            .send_motion(if green { 0.75 } else { 0.25 }, 0.5)?;
                    }
                }
                // Metadata notifications also wake this condition variable.
                let (frame, _, _, _) = loop {
                    let left = timeout
                        .checked_sub(start.elapsed())
                        .context("no visible input echo")?;
                    if let Some(item) =
                        shared.latest.wait_and_take_frame(shared.close_flag(), left)?
                    {
                        break item;
                    }
                    anyhow::ensure!(!shared.is_closed(), "early close");
                };
                let raw = match frame {
                    DecodedFrame::Cpu(raw) => raw,
                    #[cfg(any(target_os = "linux", target_os = "windows"))]
                    DecodedFrame::Cuda(_) => bail!("CPU readback required"),
                };
                let expected = if green {
                    PatchColor::Green
                } else {
                    PatchColor::Magenta
                };
                anyhow::ensure!(
                    classify_center_patch(&raw)? == expected,
                    "wrong color for input {i}"
                );
                let decoded = start.elapsed();
                anyhow::ensure!(
                    present_frame_timed(&mut canvas, &mut target, &raw, None, None, None)?,
                    "SDL rejected the frame"
                );
                let shown = start.elapsed();
                if i > 0 {
                    let injection = times
                        .recv_timeout(timeout)?
                        .checked_duration_since(start)
                        .context("stale injection")?;
                    eprintln!(
                        "ECHO {height} {} {i} {} {} {}",
                        if key { "key" } else { "mouse" },
                        injection.as_micros(),
                        decoded.as_micros(),
                        shown.as_micros()
                    );
                }
                push_recycled_frame_buf(&shared.recycle_pool, raw.data);
            }
            anyhow::ensure!(workers.telemetry_counters.snapshot().decode_errors == 0);
            Ok::<_, anyhow::Error>(())
        }
        .await;
        shared.mark_closed();
        workers.abort_and_close(b"echo done").await;
        stop.store(true, Ordering::Release);
        tokio::time::timeout(timeout, host).await???;
        result?;
    }
    Ok(())
}
