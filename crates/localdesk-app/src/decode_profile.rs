//! Opt-in, process-local frame diagnostics. Never change the video header or
//! telemetry schema. The writer owns the file; the last user drains and joins it.
use std::fs::OpenOptions;
use std::io::{BufWriter, Write};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Instant;

use anyhow::{Context, Result};
use localdesk_core::EncodedPacket;
use localdesk_media::DecodeProfile;
use localdesk_proto::FrameTimestamps;

#[derive(Clone, Default)]
pub(crate) struct Profile(Option<Arc<Writer>>);

struct Writer {
    tx: Option<mpsc::SyncSender<Record>>,
    worker: Option<thread::JoinHandle<std::io::Result<()>>>,
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(worker) = self.worker.take() {
            match worker.join() {
                Ok(Ok(())) => {}
                Ok(Err(err)) => eprintln!("decode profile write failed: {err}"),
                Err(_) => eprintln!("decode profile writer panicked"),
            }
        }
    }
}

impl Profile {
    pub(crate) fn from_env() -> Result<Self> {
        let Some(path) = std::env::var_os("LOCALDESK_DECODE_PROFILE").filter(|s| !s.is_empty()) else {
            return Ok(Self::default());
        };
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("open LOCALDESK_DECODE_PROFILE {path:?}"))?;
        // Limit memory on slow storage. Backpressure is preferable to silently
        // losing expensive frames and biasing the distribution.
        let (tx, rx) = mpsc::sync_channel::<Record>(512);
        let worker = thread::Builder::new()
            .name("decode-profile".into())
            .spawn(move || {
                let mut out = BufWriter::with_capacity(128 * 1024, file);
                for (i, row) in rx.into_iter().enumerate() {
                    serde_json::to_writer(&mut out, &row.json())?;
                    out.write_all(b"\n")?;
                    if i % 64 == 63 {
                        out.flush()?;
                    }
                }
                out.flush()
            })?;
        Ok(Self(Some(Arc::new(Writer {
            tx: Some(tx),
            worker: Some(worker),
        }))))
    }

    pub(crate) fn start(&self, pkt: &EncodedPacket) -> Option<Box<FrameProfile>> {
        let writer = self.0.as_ref()?;
        Some(Box::new(FrameProfile {
            writer: Arc::clone(writer),
            ready: None,
            row: Record {
                frame_seq: pkt.header.seq,
                recv_us: pkt.header.timestamps.recv_us,
                is_keyframe: pkt.header.is_keyframe,
                payload_bytes: pkt.payload.len(),
                chroma: crate::observability::chroma_tag(pkt.header.chroma),
                outcome: "unpresented",
                ..Default::default()
            },
        }))
    }
}

#[derive(Default)]
struct Record {
    frame_seq: u64,
    recv_us: u64,
    width: u32,
    height: u32,
    is_keyframe: bool,
    payload_bytes: usize,
    chroma: &'static str,
    decode: DecodeProfile,
    decode_queue_us: u64,
    ui_wait_us: Option<u64>,
    render: RenderTimes,
    recv_to_present_us: Option<u64>,
    render_driver: Option<String>,
    outcome: &'static str,
    warmup: Option<bool>,
}

impl Record {
    fn json(&self) -> serde_json::Value {
        let d = &self.decode;
        serde_json::json!({
            "source": "decode",
            "outcome": self.outcome,
            "warmup": self.warmup,
            "frame_seq": self.frame_seq, "recv_us": self.recv_us,
            "width": self.width, "height": self.height, "chroma": self.chroma,
            "is_keyframe": self.is_keyframe, "payload_bytes": self.payload_bytes,
            "decoder_name": d.decoder_name, "hw_pix_fmt": d.hw_pix_fmt,
            "sw_pix_fmt": d.sw_pix_fmt, "convert_branch": d.convert_branch,
            "packet_prepare_us": d.packet_prepare_us,
            "decode_submit_receive_us": d.decode_submit_receive_us,
            "hw_download_us": d.hw_download_us, "hw_download_retries": d.hw_download_retries,
            "cpu_convert_us": d.cpu_convert_us, "decode_total_us": d.decode_total_us,
            "overwritten_before_present": self.outcome == "overwritten",
            "decode_queue_us": self.decode_queue_us, "ui_wait_us": self.ui_wait_us,
            "texture_recreate_us": self.render.texture_recreate_us,
            "texture_update_us": self.render.texture_update_us,
            "draw_present_us": self.render.draw_present_us,
            "map_us": self.render.map_us,
            "copy_us": self.render.copy_us,
            "unmap_us": self.render.unmap_us,
            "fence_wait_us": self.render.fence_wait_us,
            "draw_surface_us": self.render.draw_surface_us,
            "fence_create_us": self.render.fence_create_us,
            "draw_us": self.render.draw_us,
            "swap_us": self.render.swap_us,
            "busy_retries": self.render.busy_retries,
            "recv_to_present_us": self.recv_to_present_us, "render_driver": self.render_driver,
        })
    }
}

#[derive(Default)]
pub(crate) struct RenderTimes {
    pub texture_recreate_us: u64,
    pub texture_update_us: u64,
    pub draw_present_us: u64,
    // CPU wall time inside driver calls, not GPU execution duration.
    pub map_us: u64,
    pub copy_us: u64,
    pub unmap_us: u64,
    pub fence_wait_us: u64,
    pub draw_surface_us: u64,
    pub fence_create_us: u64,
    pub draw_us: u64,
    pub swap_us: u64,
    pub busy_retries: u64,
}

/// Follows the frame through the single-slot handoff. A shutdown with a pending
/// frame is distinct from both a replacement and a successful UI consumption.
pub(crate) struct FrameProfile {
    writer: Arc<Writer>,
    ready: Option<Instant>,
    row: Record,
}

impl FrameProfile {
    pub(crate) fn decode(&mut self) -> &mut DecodeProfile {
        &mut self.row.decode
    }

    pub(crate) fn decoded(&mut self, start_us: u64, width: u32, height: u32) {
        self.ready = Some(Instant::now());
        self.row.width = width;
        self.row.height = height;
        self.row.decode_queue_us = start_us.saturating_sub(self.row.recv_us);
    }

    pub(crate) fn verify(&mut self, warmup: bool) {
        self.row.outcome = "verify_latency";
        self.row.warmup = Some(warmup);
    }

    pub(crate) fn overwritten(&mut self) {
        self.row.outcome = "overwritten";
    }

    pub(crate) fn take_for_ui(&mut self) {
        self.row.ui_wait_us = self.ready.map(|t| t.elapsed().as_micros() as u64);
    }

    pub(crate) fn render(&mut self) -> &mut RenderTimes {
        &mut self.row.render
    }

    pub(crate) fn consumed(&mut self, driver: &str, ts: FrameTimestamps) {
        self.row.outcome = if driver == "headless" {
            "headless"
        } else {
            "presented"
        };
        self.row.render_driver = Some(match driver {
            "cuda-gl" => "cuda_gl",
            other => other,
        }.to_owned());
        self.row.recv_to_present_us = Some(ts.present_us.saturating_sub(ts.recv_us));
    }
}

impl Drop for FrameProfile {
    fn drop(&mut self) {
        if self.ready.is_some() {
            if let Some(tx) = &self.writer.tx {
                // A disconnected writer reports its I/O error on join.
                let _ = tx.send(std::mem::take(&mut self.row));
            }
        }
    }
}
