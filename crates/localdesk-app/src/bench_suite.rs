use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use localdesk_media::EncoderPreference;
use serde::{Deserialize, Serialize};

use crate::observability::{is_hardware_decoder, is_hardware_encoder};
use crate::sys_metrics::{
    collect_host_env, sample_remote_host_resources_ssh, HostEnvInfo, ResourceSampleSummary,
};
use crate::verify::{self, VerifySuiteReport};
use crate::viewer::BenchRemoteReport;

pub(crate) const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone)]
pub(crate) struct BenchLocalOptions {
    pub encoder: EncoderPreference,
    pub width: u32,
    pub height: u32,
    pub require_hw: bool,
    pub rounds: usize,
    pub out: Option<PathBuf>,
    pub json: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct BenchRemoteSuiteOptions {
    pub addr: SocketAddr,
    pub fingerprint: Option<String>,
    pub token: Option<String>,
    pub duration_secs: u64,
    pub cursor_probes: usize,
    pub mtp_probes: usize,
    pub headless: bool,
    pub rounds: usize,
    pub require_hw: bool,
    pub host_ssh: Option<String>,
    pub out: Option<PathBuf>,
    pub json: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct BenchCompareOptions {
    pub baseline: PathBuf,
    pub candidate: PathBuf,
    pub fail_on_regression: bool,
    pub json: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BenchEnvironment {
    pub version: String,
    pub git_commit: String,
    pub git_dirty: bool,
    pub build_profile: String,
    pub local_host: HostEnvInfo,
    pub remote_target: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BenchRunConfig {
    pub rounds: usize,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub encoder_pref: Option<String>,
    pub duration_secs: Option<u64>,
    pub cursor_probes: Option<usize>,
    pub mtp_probes: Option<usize>,
    pub headless: Option<bool>,
    pub require_hw: bool,
    pub host_ssh: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PathCheckSummary {
    pub resolution: String,
    pub chroma: String,
    pub encoder: String,
    pub decoder: String,
    pub hw_accel: bool,
    pub mode: Option<String>,
    pub video_driver: Option<String>,
    pub renderer: Option<String>,
    pub datagrams_enabled: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BenchGateRow {
    pub name: String,
    pub measured: String,
    pub threshold: String,
    pub passed: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MetricDirection {
    LowerIsBetter,
    HigherIsBetter,
    Info,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct MetricDistribution {
    pub unit: String,
    pub direction: MetricDirection,
    pub samples: Vec<f64>,
    pub min: f64,
    pub median: f64,
    pub max: f64,
    pub mean: f64,
}

impl MetricDistribution {
    pub(crate) fn from_samples(
        unit: &str,
        direction: MetricDirection,
        raw: &[f64],
    ) -> Option<Self> {
        let samples: Vec<f64> = raw.iter().copied().filter(|v| v.is_finite()).collect();
        if samples.is_empty() {
            return None;
        }
        let mut sorted = samples.clone();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let n = sorted.len();
        let median = if n % 2 == 1 {
            sorted[n / 2]
        } else {
            (sorted[n / 2 - 1] + sorted[n / 2]) * 0.5
        };
        let sum: f64 = sorted.iter().sum();
        Some(Self {
            unit: unit.to_string(),
            direction,
            samples,
            min: sorted[0],
            median,
            max: sorted[n - 1],
            mean: sum / n as f64,
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct BenchResourcesSummary {
    pub local_process: Option<ResourceSampleSummary>,
    pub viewer_process: Option<ResourceSampleSummary>,
    pub remote_host: Option<ResourceSampleSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct UnifiedBenchReport {
    pub schema_version: u32,
    pub suite: String,
    pub timestamp_utc_ms: u64,
    pub environment: BenchEnvironment,
    pub config: BenchRunConfig,
    pub path_check: PathCheckSummary,
    pub gates: Vec<BenchGateRow>,
    pub all_gates_passed: bool,
    pub metrics: BTreeMap<String, MetricDistribution>,
    pub rounds: Vec<serde_json::Value>,
    pub resources: BenchResourcesSummary,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CompareVerdict {
    Improved,
    Regressed,
    Unchanged,
    Info,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CompareDiffRow {
    pub metric: String,
    pub unit: String,
    pub direction: MetricDirection,
    pub baseline_median: f64,
    pub candidate_median: f64,
    pub delta: f64,
    pub delta_pct: Option<f64>,
    pub verdict: CompareVerdict,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CompareSummary {
    pub suite: String,
    pub baseline_commit: String,
    pub candidate_commit: String,
    pub warnings: Vec<String>,
    pub candidate_gates_passed: bool,
    pub failed_gates: Vec<String>,
    pub improved_count: usize,
    pub regressed_count: usize,
    pub unchanged_count: usize,
    pub rows: Vec<CompareDiffRow>,
}

fn current_utc_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn build_environment(remote_target: Option<String>) -> BenchEnvironment {
    BenchEnvironment {
        version: env!("CARGO_PKG_VERSION").to_string(),
        git_commit: env!("LOCALDESK_GIT_COMMIT").to_string(),
        git_dirty: env!("LOCALDESK_GIT_DIRTY") == "true",
        build_profile: if cfg!(debug_assertions) {
            "debug".to_string()
        } else {
            "release".to_string()
        },
        local_host: collect_host_env(),
        remote_target,
    }
}

fn insert_metric(
    map: &mut BTreeMap<String, MetricDistribution>,
    key: &str,
    unit: &str,
    direction: MetricDirection,
    samples: &[f64],
) {
    if let Some(dist) = MetricDistribution::from_samples(unit, direction, samples) {
        map.insert(key.to_string(), dist);
    }
}

fn insert_resource_metrics(
    map: &mut BTreeMap<String, MetricDistribution>,
    prefix: &str,
    samples: &[&ResourceSampleSummary],
) {
    let collect_opt = |f: fn(&ResourceSampleSummary) -> Option<f64>| -> Vec<f64> {
        samples.iter().filter_map(|s| f(s)).collect()
    };
    insert_metric(
        map,
        &format!("{prefix}.cpu_avg_pct"),
        "%",
        MetricDirection::LowerIsBetter,
        &collect_opt(|s| s.cpu_avg_pct),
    );
    insert_metric(
        map,
        &format!("{prefix}.cpu_peak_pct"),
        "%",
        MetricDirection::LowerIsBetter,
        &collect_opt(|s| s.cpu_peak_pct),
    );
    insert_metric(
        map,
        &format!("{prefix}.rss_peak_mib"),
        "MiB",
        MetricDirection::LowerIsBetter,
        &collect_opt(|s| s.rss_peak_mib),
    );
    insert_metric(
        map,
        &format!("{prefix}.gpu_util_avg_pct"),
        "%",
        MetricDirection::LowerIsBetter,
        &collect_opt(|s| s.gpu_util_avg_pct),
    );
    insert_metric(
        map,
        &format!("{prefix}.gpu_enc_avg_pct"),
        "%",
        MetricDirection::LowerIsBetter,
        &collect_opt(|s| s.gpu_enc_avg_pct),
    );
    insert_metric(
        map,
        &format!("{prefix}.gpu_dec_avg_pct"),
        "%",
        MetricDirection::LowerIsBetter,
        &collect_opt(|s| s.gpu_dec_avg_pct),
    );
    insert_metric(
        map,
        &format!("{prefix}.vram_peak_mib"),
        "MiB",
        MetricDirection::LowerIsBetter,
        &collect_opt(|s| s.vram_peak_mib),
    );
    insert_metric(
        map,
        &format!("{prefix}.gpu_vram_total_used_peak_mib"),
        "MiB",
        MetricDirection::LowerIsBetter,
        &collect_opt(|s| s.gpu_vram_total_used_peak_mib),
    );
}

fn median_opt(vals: Vec<f64>) -> Option<f64> {
    MetricDistribution::from_samples("", MetricDirection::Info, &vals).map(|d| d.median)
}

fn max_opt(vals: Vec<f64>) -> Option<f64> {
    vals.into_iter()
        .filter(|v| v.is_finite())
        .reduce(f64::max)
}

fn aggregate_resource_summaries(items: &[&ResourceSampleSummary]) -> ResourceSampleSummary {
    let pick = |f: fn(&ResourceSampleSummary) -> Option<f64>| -> Vec<f64> {
        items.iter().filter_map(|s| f(s)).collect()
    };
    let sample_count = items.iter().map(|s| s.sample_count).sum();
    let elapsed_secs = items.iter().map(|s| s.elapsed_secs).sum();
    ResourceSampleSummary {
        sample_count,
        elapsed_secs,
        cpu_avg_pct: median_opt(pick(|s| s.cpu_avg_pct)),
        cpu_peak_pct: max_opt(pick(|s| s.cpu_peak_pct)),
        rss_avg_mib: median_opt(pick(|s| s.rss_avg_mib)),
        rss_peak_mib: max_opt(pick(|s| s.rss_peak_mib)),
        gpu_util_avg_pct: median_opt(pick(|s| s.gpu_util_avg_pct)),
        gpu_util_peak_pct: max_opt(pick(|s| s.gpu_util_peak_pct)),
        gpu_enc_avg_pct: median_opt(pick(|s| s.gpu_enc_avg_pct)),
        gpu_enc_peak_pct: max_opt(pick(|s| s.gpu_enc_peak_pct)),
        gpu_dec_avg_pct: median_opt(pick(|s| s.gpu_dec_avg_pct)),
        gpu_dec_peak_pct: max_opt(pick(|s| s.gpu_dec_peak_pct)),
        vram_avg_mib: median_opt(pick(|s| s.vram_avg_mib)),
        vram_peak_mib: max_opt(pick(|s| s.vram_peak_mib)),
        gpu_vram_total_used_peak_mib: max_opt(pick(|s| s.gpu_vram_total_used_peak_mib)),
    }
}

fn collect_local_metrics(rounds: &[VerifySuiteReport]) -> BTreeMap<String, MetricDistribution> {
    let mut m = BTreeMap::new();
    let v = |f: fn(&VerifySuiteReport) -> f64| -> Vec<f64> { rounds.iter().map(f).collect() };
    let v_opt = |f: fn(&VerifySuiteReport) -> Option<f64>| -> Vec<f64> {
        rounds.iter().filter_map(f).collect()
    };

    insert_metric(
        &mut m,
        "quality.ssim_luma",
        "",
        MetricDirection::HigherIsBetter,
        &v(|r| r.quality.ssim_luma),
    );
    insert_metric(
        &mut m,
        "quality.psnr_rgb_db",
        "dB",
        MetricDirection::HigherIsBetter,
        &v(|r| r.quality.psnr_rgb_db),
    );
    insert_metric(
        &mut m,
        "quality.stroke_retention_pct",
        "%",
        MetricDirection::HigherIsBetter,
        &v(|r| r.quality.stroke_retention_pct),
    );
    insert_metric(
        &mut m,
        "quality.chroma_gain_444_vs_420_db",
        "dB",
        MetricDirection::HigherIsBetter,
        &v(|r| r.quality.chroma_gain_db),
    );

    for (prefix, pick_lat) in [
        ("steady_420", (|r: &VerifySuiteReport| &r.latency_420) as fn(&VerifySuiteReport) -> &verify::VerifyLatencySnapshot),
        ("steady_444", (|r: &VerifySuiteReport| &r.latency_444) as fn(&VerifySuiteReport) -> &verify::VerifyLatencySnapshot),
    ] {
        let fps: Vec<f64> = rounds.iter().map(|r| pick_lat(r).fps).collect();
        let enc_p50: Vec<f64> = rounds.iter().map(|r| pick_lat(r).encode_p50_ms).collect();
        let enc_p95: Vec<f64> = rounds.iter().map(|r| pick_lat(r).encode_p95_ms).collect();
        let dec_p50: Vec<f64> = rounds.iter().map(|r| pick_lat(r).decode_p50_ms).collect();
        let dec_p95: Vec<f64> = rounds.iter().map(|r| pick_lat(r).decode_p95_ms).collect();
        let tot_p50: Vec<f64> = rounds.iter().map(|r| pick_lat(r).total_p50_ms).collect();
        let tot_p95: Vec<f64> = rounds.iter().map(|r| pick_lat(r).total_p95_ms).collect();
        let jit_p95: Vec<f64> = rounds.iter().map(|r| pick_lat(r).jitter_p95_ms).collect();
        let kbps: Vec<f64> = rounds.iter().map(|r| pick_lat(r).bitrate_kbps).collect();

        insert_metric(&mut m, &format!("{prefix}.fps"), "fps", MetricDirection::HigherIsBetter, &fps);
        insert_metric(&mut m, &format!("{prefix}.encode_p50_ms"), "ms", MetricDirection::LowerIsBetter, &enc_p50);
        insert_metric(&mut m, &format!("{prefix}.encode_p95_ms"), "ms", MetricDirection::LowerIsBetter, &enc_p95);
        insert_metric(&mut m, &format!("{prefix}.decode_p50_ms"), "ms", MetricDirection::LowerIsBetter, &dec_p50);
        insert_metric(&mut m, &format!("{prefix}.decode_p95_ms"), "ms", MetricDirection::LowerIsBetter, &dec_p95);
        insert_metric(&mut m, &format!("{prefix}.total_p50_ms"), "ms", MetricDirection::LowerIsBetter, &tot_p50);
        insert_metric(&mut m, &format!("{prefix}.total_p95_ms"), "ms", MetricDirection::LowerIsBetter, &tot_p95);
        insert_metric(&mut m, &format!("{prefix}.jitter_p95_ms"), "ms", MetricDirection::LowerIsBetter, &jit_p95);
        insert_metric(&mut m, &format!("{prefix}.bitrate_kbps"), "kbps", MetricDirection::Info, &kbps);
    }

    insert_metric(&mut m, "recovery.pli_420_ms", "ms", MetricDirection::LowerIsBetter, &v(|r| r.recovery.pli_420_ms));
    insert_metric(&mut m, "recovery.pli_444_ms", "ms", MetricDirection::LowerIsBetter, &v(|r| r.recovery.pli_444_ms));
    insert_metric(&mut m, "recovery.control_rtt_p95_ms", "ms", MetricDirection::LowerIsBetter, &v_opt(|r| r.recovery.control_rtt_p95_ms));
    insert_metric(&mut m, "recovery.resize_max_ms", "ms", MetricDirection::LowerIsBetter, &v_opt(|r| r.recovery.resize_recovery_max_ms));
    insert_metric(&mut m, "recovery.monitor_switch_max_ms", "ms", MetricDirection::LowerIsBetter, &v_opt(|r| r.recovery.monitor_switch_max_ms));
    insert_metric(&mut m, "recovery.idle_resume_ttff_ms", "ms", MetricDirection::LowerIsBetter, &v_opt(|r| r.recovery.idle_resume_ttff_ms));

    let res_refs: Vec<&ResourceSampleSummary> = rounds.iter().map(|r| &r.steady_444_resources).collect();
    insert_resource_metrics(&mut m, "resource.local", &res_refs);
    m
}

fn collect_remote_metrics(
    rounds: &[BenchRemoteReport],
    host_resources: &[Option<ResourceSampleSummary>],
) -> BTreeMap<String, MetricDistribution> {
    let mut m = BTreeMap::new();
    let v = |f: fn(&BenchRemoteReport) -> f64| -> Vec<f64> { rounds.iter().map(f).collect() };
    let v_opt = |f: fn(&BenchRemoteReport) -> Option<f64>| -> Vec<f64> {
        rounds.iter().filter_map(f).collect()
    };

    insert_metric(&mut m, "cursor_rtt.p50_ms", "ms", MetricDirection::LowerIsBetter, &v_opt(|r| r.cursor_rtt.as_ref().map(|c| c.p50_ms)));
    insert_metric(&mut m, "cursor_rtt.p95_ms", "ms", MetricDirection::LowerIsBetter, &v_opt(|r| r.cursor_rtt.as_ref().map(|c| c.p95_ms)));
    insert_metric(&mut m, "cursor_rtt.p99_ms", "ms", MetricDirection::LowerIsBetter, &v_opt(|r| r.cursor_rtt.as_ref().map(|c| c.p99_ms)));

    insert_metric(&mut m, "mtp.p50_ms", "ms", MetricDirection::LowerIsBetter, &v_opt(|r| r.motion_to_photon.as_ref().map(|p| p.p50_ms)));
    insert_metric(&mut m, "mtp.p95_ms", "ms", MetricDirection::LowerIsBetter, &v_opt(|r| r.motion_to_photon.as_ref().map(|p| p.p95_ms)));
    insert_metric(&mut m, "mtp.p99_ms", "ms", MetricDirection::LowerIsBetter, &v_opt(|r| r.motion_to_photon.as_ref().map(|p| p.p99_ms)));
    insert_metric(&mut m, "mtp.input_to_cap_p50_ms", "ms", MetricDirection::LowerIsBetter, &v_opt(|r| r.mtp_breakdown.as_ref().and_then(|b| b.input_to_cap.as_ref()).map(|p| p.p50_ms)));
    insert_metric(&mut m, "mtp.cap_to_enc_p50_ms", "ms", MetricDirection::LowerIsBetter, &v_opt(|r| r.mtp_breakdown.as_ref().and_then(|b| b.cap_to_enc.as_ref()).map(|p| p.p50_ms)));
    insert_metric(&mut m, "mtp.enc_to_send_p50_ms", "ms", MetricDirection::LowerIsBetter, &v_opt(|r| r.mtp_breakdown.as_ref().and_then(|b| b.enc_to_send.as_ref()).map(|p| p.p50_ms)));
    insert_metric(&mut m, "mtp.net_p50_ms", "ms", MetricDirection::LowerIsBetter, &v_opt(|r| r.mtp_breakdown.as_ref().and_then(|b| b.net.as_ref()).map(|p| p.p50_ms)));
    insert_metric(&mut m, "mtp.dec_p50_ms", "ms", MetricDirection::LowerIsBetter, &v_opt(|r| r.mtp_breakdown.as_ref().and_then(|b| b.dec.as_ref()).map(|p| p.p50_ms)));
    insert_metric(&mut m, "mtp.prs_p50_ms", "ms", MetricDirection::LowerIsBetter, &v_opt(|r| r.mtp_breakdown.as_ref().and_then(|b| b.prs.as_ref()).map(|p| p.p50_ms)));

    insert_metric(&mut m, "smoothness.avg_fps", "fps", MetricDirection::HigherIsBetter, &v(|r| r.smoothness.avg_fps));
    insert_metric(&mut m, "smoothness.fps_5pct_low", "fps", MetricDirection::HigherIsBetter, &v(|r| r.smoothness.fps_5pct_low));
    insert_metric(&mut m, "smoothness.fps_1pct_low", "fps", MetricDirection::HigherIsBetter, &v(|r| r.smoothness.fps_1pct_low));
    insert_metric(&mut m, "smoothness.dt_p95_ms", "ms", MetricDirection::LowerIsBetter, &v(|r| r.smoothness.dt_p95_ms));
    insert_metric(&mut m, "smoothness.dt_p99_ms", "ms", MetricDirection::LowerIsBetter, &v(|r| r.smoothness.dt_p99_ms));
    insert_metric(&mut m, "smoothness.jitter_p95_ms", "ms", MetricDirection::LowerIsBetter, &v(|r| r.smoothness.jitter_p95_ms));
    insert_metric(&mut m, "smoothness.stutter_gt25_pct", "%", MetricDirection::LowerIsBetter, &v(|r| r.smoothness.stutter_gt25_pct));
    insert_metric(&mut m, "smoothness.stutter_gt33_pct", "%", MetricDirection::LowerIsBetter, &v(|r| r.smoothness.stutter_gt33_pct));
    insert_metric(&mut m, "smoothness.stutter_gt50_pct", "%", MetricDirection::LowerIsBetter, &v(|r| r.smoothness.stutter_gt50_pct));

    insert_metric(&mut m, "network.quic_rtt_ms", "ms", MetricDirection::Info, &v(|r| r.quic_rtt_ms));
    insert_metric(&mut m, "network.quic_min_rtt_ms", "ms", MetricDirection::Info, &v(|r| r.quic_min_rtt_ms));
    insert_metric(&mut m, "network.ping_min_rtt_ms", "ms", MetricDirection::Info, &v_opt(|r| r.ping_min_rtt_ms));
    insert_metric(&mut m, "network.quic_loss_pct", "%", MetricDirection::LowerIsBetter, &v(|r| r.quic_loss_pct));
    insert_metric(&mut m, "network.video_bitrate_kbps", "kbps", MetricDirection::Info, &v(|r| r.video_bitrate_kbps));

    insert_metric(&mut m, "pipeline.queue_overwrites", "frames", MetricDirection::LowerIsBetter, &v(|r| r.queue_overwrites as f64));
    insert_metric(&mut m, "pipeline.decode_errors", "frames", MetricDirection::LowerIsBetter, &v(|r| r.decode_errors as f64));
    insert_metric(&mut m, "pipeline.encode_p50_ms", "ms", MetricDirection::LowerIsBetter, &v_opt(|r| r.encode_ms.as_ref().map(|s| s.p50_ms)));
    insert_metric(&mut m, "pipeline.encode_p95_ms", "ms", MetricDirection::LowerIsBetter, &v_opt(|r| r.encode_ms.as_ref().map(|s| s.p95_ms)));
    insert_metric(&mut m, "pipeline.net_p50_ms", "ms", MetricDirection::LowerIsBetter, &v_opt(|r| r.net_ms.as_ref().map(|s| s.p50_ms)));
    insert_metric(&mut m, "pipeline.net_p95_ms", "ms", MetricDirection::LowerIsBetter, &v_opt(|r| r.net_ms.as_ref().map(|s| s.p95_ms)));
    insert_metric(&mut m, "pipeline.decode_p50_ms", "ms", MetricDirection::LowerIsBetter, &v_opt(|r| r.decode_ms.as_ref().map(|s| s.p50_ms)));
    insert_metric(&mut m, "pipeline.decode_p95_ms", "ms", MetricDirection::LowerIsBetter, &v_opt(|r| r.decode_ms.as_ref().map(|s| s.p95_ms)));
    insert_metric(&mut m, "pipeline.decode_queue_p95_ms", "ms", MetricDirection::LowerIsBetter, &v_opt(|r| r.decode_queue_ms.as_ref().map(|s| s.p95_ms)));
    insert_metric(&mut m, "pipeline.decode_exec_p50_ms", "ms", MetricDirection::LowerIsBetter, &v_opt(|r| r.decode_exec_ms.as_ref().map(|s| s.p50_ms)));
    insert_metric(&mut m, "pipeline.decode_exec_p95_ms", "ms", MetricDirection::LowerIsBetter, &v_opt(|r| r.decode_exec_ms.as_ref().map(|s| s.p95_ms)));
    insert_metric(&mut m, "pipeline.present_p50_ms", "ms", MetricDirection::LowerIsBetter, &v_opt(|r| r.present_ms.as_ref().map(|s| s.p50_ms)));
    insert_metric(&mut m, "pipeline.present_p95_ms", "ms", MetricDirection::LowerIsBetter, &v_opt(|r| r.present_ms.as_ref().map(|s| s.p95_ms)));
    insert_metric(&mut m, "pipeline.total_p50_ms", "ms", MetricDirection::LowerIsBetter, &v_opt(|r| r.total_ms.as_ref().map(|s| s.p50_ms)));
    insert_metric(&mut m, "pipeline.total_p95_ms", "ms", MetricDirection::LowerIsBetter, &v_opt(|r| r.total_ms.as_ref().map(|s| s.p95_ms)));
    insert_metric(&mut m, "pipeline.total_p99_ms", "ms", MetricDirection::LowerIsBetter, &v_opt(|r| r.total_ms.as_ref().map(|s| s.p99_ms)));
    insert_metric(&mut m, "pipeline.active_jitter_p95_ms", "ms", MetricDirection::LowerIsBetter, &v_opt(|r| r.active_jitter_ms.as_ref().map(|s| s.p95_ms)));

    let viewer_refs: Vec<&ResourceSampleSummary> = rounds.iter().map(|r| &r.viewer_resources).collect();
    insert_resource_metrics(&mut m, "resource.viewer", &viewer_refs);

    let host_refs: Vec<&ResourceSampleSummary> = host_resources.iter().filter_map(|o| o.as_ref()).collect();
    if !host_refs.is_empty() {
        insert_resource_metrics(&mut m, "resource.host", &host_refs);
    }
    m
}

fn write_json_out(path: &Path, report: &UnifiedBenchReport) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create parent dir {}", parent.display()))?;
        }
    }
    let body = serde_json::to_string_pretty(report)?;
    std::fs::write(path, body).with_context(|| format!("write report {}", path.display()))
}

fn print_unified_report(report: &UnifiedBenchReport) {
    let env = &report.environment;
    let dirty_mark = if env.git_dirty { "-dirty" } else { "" };
    println!(
        "\n=== LocalDesk Unified Benchmark [{}] ({} rounds) ===",
        report.suite, report.config.rounds
    );
    println!(
        "Build  : v{} ({}{}) [{}] | Host: {} {} ({}, {} cores){}",
        env.version,
        env.git_commit,
        dirty_mark,
        env.build_profile,
        env.local_host.os,
        env.local_host.arch,
        env.local_host.cpu_model,
        env.local_host.cpu_cores,
        env.local_host
            .gpu
            .as_ref()
            .map(|g| format!(" | GPU: {} ({})", g.name, g.driver_version))
            .unwrap_or_default()
    );
    let pc = &report.path_check;
    println!(
        "Path   : {} {} | [{} -> {}] | hw_accel={}{}{}",
        pc.resolution,
        pc.chroma,
        pc.encoder,
        pc.decoder,
        pc.hw_accel,
        pc.mode
            .as_ref()
            .map(|m| format!(" | mode={m}"))
            .unwrap_or_default(),
        pc.renderer
            .as_ref()
            .map(|r| format!(" ({r})"))
            .unwrap_or_default()
    );
    println!("--------------------------------------------------------------------------------------");
    println!(
        "{:<34} | {:>10} | {:>10} | {:>10} | {}",
        "Metric", "Min", "Median", "Max", "Unit"
    );
    println!("--------------------------------------------------------------------------------------");
    for (name, dist) in &report.metrics {
        println!(
            "{:<34} | {:>10.2} | {:>10.2} | {:>10.2} | {}",
            name, dist.min, dist.median, dist.max, dist.unit
        );
    }
    println!("--------------------------------------------------------------------------------------");
    println!("Gates ({} total):", report.gates.len());
    for g in &report.gates {
        println!(
            "  [{}] {:<30} : {} (threshold: {})",
            if g.passed { "PASS" } else { "FAIL" },
            g.name,
            g.measured,
            g.threshold
        );
    }
    println!(
        "RESULT : {}\n",
        if report.all_gates_passed {
            "ALL GATES PASSED"
        } else {
            "GATE FAILURE"
        }
    );
}

pub(crate) async fn run_bench_local(opts: BenchLocalOptions) -> Result<()> {
    let total_rounds = opts.rounds.max(1);
    let mut rounds = Vec::with_capacity(total_rounds);
    for idx in 0..total_rounds {
        eprintln!(
            "[bench local] running round {}/{} ({}x{}, {})...",
            idx + 1,
            total_rounds,
            opts.width,
            opts.height,
            if opts.require_hw { "require_hw" } else { "allow_sw" }
        );
        let r = verify::run_verify_report(opts.encoder, opts.width, opts.height, opts.require_hw)
            .await
            .with_context(|| format!("local benchmark round {}/{total_rounds}", idx + 1))?;
        rounds.push(r);
    }

    let first = &rounds[0];
    let hw_all = rounds
        .iter()
        .all(|r| r.latency_444.hw_accel && r.latency_420.hw_accel);
    let mut gates = Vec::new();
    for (idx, r) in rounds.iter().enumerate() {
        gates.push(BenchGateRow {
            name: format!("round_{}.verify_checks", idx + 1),
            measured: format!("{}/{}", r.passed_checks, r.total_checks),
            threshold: format!("== {}", r.total_checks),
            passed: r.all_passed,
        });
    }
    if opts.require_hw {
        gates.push(BenchGateRow {
            name: "codec.hw_accel_all_rounds".to_string(),
            measured: format!("{} -> {}", first.latency_444.encoder, first.latency_444.decoder),
            threshold: "HW enc & dec".to_string(),
            passed: hw_all,
        });
    }
    let all_gates_passed = gates.iter().all(|g| g.passed);

    let res_refs: Vec<&ResourceSampleSummary> =
        rounds.iter().map(|r| &r.steady_444_resources).collect();
    let metrics = collect_local_metrics(&rounds);
    let round_values = rounds
        .iter()
        .map(serde_json::to_value)
        .collect::<std::result::Result<Vec<_>, _>>()?;

    let report = UnifiedBenchReport {
        schema_version: SCHEMA_VERSION,
        suite: "local".to_string(),
        timestamp_utc_ms: current_utc_ms(),
        environment: build_environment(None),
        config: BenchRunConfig {
            rounds: total_rounds,
            width: Some(opts.width),
            height: Some(opts.height),
            encoder_pref: Some(format!("{:?}", opts.encoder)),
            duration_secs: None,
            cursor_probes: None,
            mtp_probes: None,
            headless: None,
            require_hw: opts.require_hw,
            host_ssh: None,
        },
        path_check: PathCheckSummary {
            resolution: format!("{}x{}", opts.width, opts.height),
            chroma: "4:4:4 + 4:2:0".to_string(),
            encoder: first.latency_444.encoder.clone(),
            decoder: first.latency_444.decoder.clone(),
            hw_accel: hw_all,
            mode: Some("in-process QUIC 127.0.0.1".to_string()),
            video_driver: None,
            renderer: None,
            datagrams_enabled: Some(true),
        },
        gates,
        all_gates_passed,
        metrics,
        rounds: round_values,
        resources: BenchResourcesSummary {
            local_process: Some(aggregate_resource_summaries(&res_refs)),
            viewer_process: None,
            remote_host: None,
        },
    };

    if let Some(ref out_path) = opts.out {
        write_json_out(out_path, &report)?;
    }
    if opts.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_unified_report(&report);
        if let Some(ref out_path) = opts.out {
            println!("Saved JSON report to {}", out_path.display());
        }
    }

    if !report.all_gates_passed {
        bail!("localdesk bench local failed one or more gates");
    }
    Ok(())
}

fn parse_bench_remote_json_stdout(stdout: &str) -> Result<BenchRemoteReport> {
    let start = stdout
        .find('{')
        .ok_or_else(|| anyhow::anyhow!("bench-remote output missing JSON object"))?;
    let end = stdout
        .rfind('}')
        .ok_or_else(|| anyhow::anyhow!("bench-remote output missing closing brace"))?;
    if end < start {
        bail!("malformed JSON boundaries in bench-remote output");
    }
    serde_json::from_str::<BenchRemoteReport>(&stdout[start..=end])
        .context("parse bench-remote JSON report")
}

async fn run_bench_remote_round_subprocess(opts: BenchRemoteSuiteOptions) -> Result<BenchRemoteReport> {
    tokio::task::spawn_blocking(move || -> Result<BenchRemoteReport> {
        let exe = std::env::current_exe().context("resolve current executable for bench-remote")?;
        let mut cmd = std::process::Command::new(exe);
        cmd.args([
            "--log-level",
            "warn",
            "bench-remote",
            "--addr",
            &opts.addr.to_string(),
            "--duration-secs",
            &opts.duration_secs.to_string(),
            "--cursor-probes",
            &opts.cursor_probes.to_string(),
            "--mtp-probes",
            &opts.mtp_probes.to_string(),
            "--json",
        ]);
        if opts.headless {
            cmd.arg("--headless");
        }
        if let Some(ref fp) = opts.fingerprint {
            cmd.args(["--fingerprint", fp]);
        }
        if let Some(ref tok) = opts.token {
            cmd.args(["--token", tok]);
        }
        let out = cmd.output().context("spawn bench-remote child process")?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let stdout = String::from_utf8_lossy(&out.stdout);
            bail!(
                "bench-remote child exited with {:?}: {}{}",
                out.status.code(),
                stderr.trim(),
                if stderr.trim().is_empty() {
                    stdout.trim()
                } else {
                    ""
                }
            );
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        parse_bench_remote_json_stdout(&stdout)
    })
    .await
    .context("join bench-remote subprocess task")?
}

pub(crate) async fn run_bench_remote_suite(opts: BenchRemoteSuiteOptions) -> Result<()> {
    let total_rounds = opts.rounds.max(1);
    let mut rounds = Vec::with_capacity(total_rounds);
    let mut host_resources = Vec::with_capacity(total_rounds);

    for idx in 0..total_rounds {
        eprintln!(
            "[bench remote] running round {}/{} -> {} ({}s)...",
            idx + 1,
            total_rounds,
            opts.addr,
            opts.duration_secs
        );
        let round_opts = opts.clone();
        let ssh_target = opts.host_ssh.clone();
        let probe_dur = Duration::from_secs(opts.duration_secs.clamp(3, 15));
        let host_probe_fut = async move {
            match ssh_target {
                Some(target) => {
                    tokio::task::spawn_blocking(move || {
                        sample_remote_host_resources_ssh(&target, probe_dur)
                    })
                    .await
                    .ok()
                    .flatten()
                }
                None => None,
            }
        };
        let (round_res, host_res) =
            tokio::join!(run_bench_remote_round_subprocess(round_opts), host_probe_fut);
        let rep = round_res
            .with_context(|| format!("remote benchmark round {}/{total_rounds}", idx + 1))?;
        rounds.push(rep);
        host_resources.push(host_res);
    }

    let first = &rounds[0];
    let hw_all = rounds
        .iter()
        .all(|r| is_hardware_encoder(&r.encoder) && is_hardware_decoder(&r.decoder));
    let total_dec_err: u64 = rounds.iter().map(|r| r.decode_errors).sum();
    let total_ow: u64 = rounds.iter().map(|r| r.queue_overwrites).sum();
    let max_loss = rounds
        .iter()
        .map(|r| r.quic_loss_pct)
        .fold(0.0_f64, f64::max);
    let min_frames = rounds
        .iter()
        .map(|r| r.smoothness.frames)
        .min()
        .unwrap_or(0);

    let mut gates = Vec::new();
    if opts.require_hw {
        gates.push(BenchGateRow {
            name: "codec.hw_accel".to_string(),
            measured: format!("{} -> {}", first.encoder, first.decoder),
            threshold: "HW enc & dec".to_string(),
            passed: hw_all,
        });
    }
    gates.push(BenchGateRow {
        name: "phase_c.non_empty_frames".to_string(),
        measured: format!("min={min_frames} frames"),
        threshold: ">= 10 frames".to_string(),
        passed: min_frames >= 10,
    });
    gates.push(BenchGateRow {
        name: "pipeline.decode_errors".to_string(),
        measured: format!("{total_dec_err}"),
        threshold: "== 0".to_string(),
        passed: total_dec_err == 0,
    });
    gates.push(BenchGateRow {
        name: "pipeline.queue_overwrites".to_string(),
        measured: format!("{total_ow}"),
        threshold: "== 0".to_string(),
        passed: total_ow == 0,
    });
    gates.push(BenchGateRow {
        name: "network.quic_loss_max".to_string(),
        measured: format!("{max_loss:.2}%"),
        threshold: "<= 1.00%".to_string(),
        passed: max_loss <= 1.0,
    });
    let all_gates_passed = gates.iter().all(|g| g.passed);

    let viewer_refs: Vec<&ResourceSampleSummary> =
        rounds.iter().map(|r| &r.viewer_resources).collect();
    let host_refs: Vec<&ResourceSampleSummary> =
        host_resources.iter().filter_map(|o| o.as_ref()).collect();
    let metrics = collect_remote_metrics(&rounds, &host_resources);
    let round_values = rounds
        .iter()
        .enumerate()
        .map(|(i, r)| {
            serde_json::json!({
                "round": i + 1,
                "report": r,
                "host_resources": host_resources.get(i).and_then(|h| h.as_ref()),
            })
        })
        .collect();

    let report = UnifiedBenchReport {
        schema_version: SCHEMA_VERSION,
        suite: "remote".to_string(),
        timestamp_utc_ms: current_utc_ms(),
        environment: build_environment(Some(format!("{} ({})", first.host_name, opts.addr))),
        config: BenchRunConfig {
            rounds: total_rounds,
            width: None,
            height: None,
            encoder_pref: None,
            duration_secs: Some(opts.duration_secs),
            cursor_probes: Some(opts.cursor_probes),
            mtp_probes: Some(opts.mtp_probes),
            headless: Some(opts.headless),
            require_hw: opts.require_hw,
            host_ssh: opts.host_ssh.clone(),
        },
        path_check: PathCheckSummary {
            resolution: first.resolution.clone(),
            chroma: first.chroma.clone(),
            encoder: first.encoder.clone(),
            decoder: first.decoder.clone(),
            hw_accel: hw_all,
            mode: Some(first.mode.clone()),
            video_driver: Some(first.video_driver.clone()),
            renderer: Some(first.renderer.clone()),
            datagrams_enabled: Some(first.datagrams_enabled),
        },
        gates,
        all_gates_passed,
        metrics,
        rounds: round_values,
        resources: BenchResourcesSummary {
            local_process: None,
            viewer_process: Some(aggregate_resource_summaries(&viewer_refs)),
            remote_host: (!host_refs.is_empty())
                .then(|| aggregate_resource_summaries(&host_refs)),
        },
    };

    if let Some(ref out_path) = opts.out {
        write_json_out(out_path, &report)?;
    }
    if opts.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_unified_report(&report);
        if let Some(ref out_path) = opts.out {
            println!("Saved JSON report to {}", out_path.display());
        }
    }

    if !report.all_gates_passed {
        bail!("localdesk bench remote failed one or more gates");
    }
    Ok(())
}

fn abs_noise_floor(unit: &str) -> f64 {
    match unit {
        "ms" => 0.5,
        "fps" => 1.0,
        "%" => 2.0,
        "MiB" => 8.0,
        "dB" => 0.5,
        "kbps" => 500.0,
        "frames" => 1.0,
        _ => 0.002,
    }
}

fn classify_diff(
    direction: MetricDirection,
    unit: &str,
    baseline: f64,
    candidate: f64,
) -> CompareVerdict {
    if direction == MetricDirection::Info {
        return CompareVerdict::Info;
    }
    let delta = candidate - baseline;
    let abs_delta = delta.abs();
    let rel_ok = if baseline.abs() > 1e-9 {
        (abs_delta / baseline.abs()) >= 0.05
    } else {
        true
    };
    if abs_delta < abs_noise_floor(unit) || !rel_ok {
        return CompareVerdict::Unchanged;
    }
    match direction {
        MetricDirection::LowerIsBetter => {
            if delta < 0.0 {
                CompareVerdict::Improved
            } else {
                CompareVerdict::Regressed
            }
        }
        MetricDirection::HigherIsBetter => {
            if delta > 0.0 {
                CompareVerdict::Improved
            } else {
                CompareVerdict::Regressed
            }
        }
        MetricDirection::Info => CompareVerdict::Info,
    }
}

pub(crate) fn compare_reports(
    baseline: &UnifiedBenchReport,
    candidate: &UnifiedBenchReport,
) -> Result<CompareSummary> {
    if baseline.schema_version != SCHEMA_VERSION || candidate.schema_version != SCHEMA_VERSION {
        bail!(
            "unsupported schema_version (baseline={}, candidate={}, expected={SCHEMA_VERSION})",
            baseline.schema_version,
            candidate.schema_version
        );
    }
    if baseline.suite != candidate.suite {
        bail!(
            "cannot compare different benchmark suites ({} vs {})",
            baseline.suite,
            candidate.suite
        );
    }

    let mut warnings = Vec::new();
    let be = &baseline.environment;
    let ce = &candidate.environment;
    if be.local_host.os != ce.local_host.os || be.local_host.arch != ce.local_host.arch {
        warnings.push(format!(
            "local OS/arch mismatch: {}/{} vs {}/{}",
            be.local_host.os, be.local_host.arch, ce.local_host.os, ce.local_host.arch
        ));
    }
    if be.local_host.gpu != ce.local_host.gpu {
        warnings.push(format!(
            "GPU or driver mismatch: {:?} vs {:?}",
            be.local_host.gpu, ce.local_host.gpu
        ));
    }
    if be.git_dirty || ce.git_dirty {
        warnings.push(format!(
            "dirty git working tree detected (baseline_dirty={}, candidate_dirty={})",
            be.git_dirty, ce.git_dirty
        ));
    }
    let bp = &baseline.path_check;
    let cp = &candidate.path_check;
    if bp.resolution != cp.resolution || bp.chroma != cp.chroma {
        warnings.push(format!(
            "stream geometry/chroma mismatch: {} {} vs {} {}",
            bp.resolution, bp.chroma, cp.resolution, cp.chroma
        ));
    }
    if bp.encoder != cp.encoder
        || bp.decoder != cp.decoder
        || bp.mode != cp.mode
        || bp.renderer != cp.renderer
    {
        warnings.push(format!(
            "pipeline path mismatch: [{} -> {} {:?}/{:?}] vs [{} -> {} {:?}/{:?}]",
            bp.encoder, bp.decoder, bp.mode, bp.renderer, cp.encoder, cp.decoder, cp.mode, cp.renderer
        ));
    }
    if let (Some(b_rtt), Some(c_rtt)) = (
        baseline.metrics.get("network.quic_min_rtt_ms"),
        candidate.metrics.get("network.quic_min_rtt_ms"),
    ) {
        let diff = (c_rtt.median - b_rtt.median).abs();
        let rel = if b_rtt.median > 0.0 {
            diff / b_rtt.median
        } else {
            0.0
        };
        if diff > 5.0 || rel > 0.40 {
            warnings.push(format!(
                "network baseline min_rtt drifted significantly: {:.2}ms -> {:.2}ms",
                b_rtt.median, c_rtt.median
            ));
        }
    }

    let failed_gates: Vec<String> = candidate
        .gates
        .iter()
        .filter(|g| !g.passed)
        .map(|g| format!("{} ({} vs {})", g.name, g.measured, g.threshold))
        .collect();

    let mut rows = Vec::new();
    let mut improved_count = 0usize;
    let mut regressed_count = 0usize;
    let mut unchanged_count = 0usize;

    for (name, base_d) in &baseline.metrics {
        let Some(cand_d) = candidate.metrics.get(name) else {
            continue;
        };
        let delta = cand_d.median - base_d.median;
        let delta_pct = (base_d.median.abs() > 1e-9).then(|| delta * 100.0 / base_d.median);
        let verdict = classify_diff(cand_d.direction, &cand_d.unit, base_d.median, cand_d.median);
        match verdict {
            CompareVerdict::Improved => improved_count += 1,
            CompareVerdict::Regressed => regressed_count += 1,
            CompareVerdict::Unchanged | CompareVerdict::Info => unchanged_count += 1,
        }
        rows.push(CompareDiffRow {
            metric: name.clone(),
            unit: cand_d.unit.clone(),
            direction: cand_d.direction,
            baseline_median: base_d.median,
            candidate_median: cand_d.median,
            delta,
            delta_pct,
            verdict,
        });
    }

    Ok(CompareSummary {
        suite: candidate.suite.clone(),
        baseline_commit: baseline.environment.git_commit.clone(),
        candidate_commit: candidate.environment.git_commit.clone(),
        warnings,
        candidate_gates_passed: candidate.all_gates_passed,
        failed_gates,
        improved_count,
        regressed_count,
        unchanged_count,
        rows,
    })
}

pub(crate) fn run_bench_compare(opts: BenchCompareOptions) -> Result<()> {
    let base_raw = std::fs::read_to_string(&opts.baseline)
        .with_context(|| format!("read baseline {}", opts.baseline.display()))?;
    let cand_raw = std::fs::read_to_string(&opts.candidate)
        .with_context(|| format!("read candidate {}", opts.candidate.display()))?;
    let baseline: UnifiedBenchReport = serde_json::from_str(&base_raw)
        .with_context(|| format!("parse baseline JSON {}", opts.baseline.display()))?;
    let candidate: UnifiedBenchReport = serde_json::from_str(&cand_raw)
        .with_context(|| format!("parse candidate JSON {}", opts.candidate.display()))?;

    let summary = compare_reports(&baseline, &candidate)?;
    if opts.json {
        println!("{}", serde_json::to_string_pretty(&summary)?);
    } else {
        println!(
            "\n=== LocalDesk Benchmark Compare [{}] ({} -> {}) ===",
            summary.suite, summary.baseline_commit, summary.candidate_commit
        );
        for w in &summary.warnings {
            println!("WARNING: {w}");
        }
        if !summary.failed_gates.is_empty() {
            println!("CANDIDATE GATE FAILURES: {}", summary.failed_gates.join("; "));
        }
        println!("----------------------------------------------------------------------------------------------");
        println!(
            "{:<34} | {:>10} | {:>10} | {:>10} | {:>8} | {}",
            "Metric", "BaseMed", "CandMed", "Delta", "Delta%", "Verdict"
        );
        println!("----------------------------------------------------------------------------------------------");
        for r in &summary.rows {
            let tag = match r.verdict {
                CompareVerdict::Improved => "IMPROVED",
                CompareVerdict::Regressed => "REGRESSED",
                CompareVerdict::Unchanged => "UNCHANGED",
                CompareVerdict::Info => "INFO",
            };
            let pct_s = r
                .delta_pct
                .map(|p| format!("{p:+.1}%"))
                .unwrap_or_else(|| "n/a".to_string());
            println!(
                "{:<34} | {:>10.2} | {:>10.2} | {:>+10.2} | {:>8} | {}",
                r.metric, r.baseline_median, r.candidate_median, r.delta, pct_s, tag
            );
        }
        println!("----------------------------------------------------------------------------------------------");
        println!(
            "SUMMARY: improved={} regressed={} unchanged_or_info={} | candidate_gates_passed={}\n",
            summary.improved_count,
            summary.regressed_count,
            summary.unchanged_count,
            summary.candidate_gates_passed
        );
    }

    if opts.fail_on_regression && (summary.regressed_count > 0 || !summary.candidate_gates_passed) {
        bail!(
            "benchmark comparison failed: {} regression(s), candidate_gates_passed={}",
            summary.regressed_count,
            summary.candidate_gates_passed
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys_metrics::GpuEnvInfo;

    fn sample_report(commit: &str, mtp_med: f64, cpu_med: f64, min_rtt: f64) -> UnifiedBenchReport {
        let mut metrics = BTreeMap::new();
        insert_metric(
            &mut metrics,
            "mtp.p50_ms",
            "ms",
            MetricDirection::LowerIsBetter,
            &[mtp_med],
        );
        insert_metric(
            &mut metrics,
            "resource.viewer.cpu_avg_pct",
            "%",
            MetricDirection::LowerIsBetter,
            &[cpu_med],
        );
        insert_metric(
            &mut metrics,
            "network.quic_min_rtt_ms",
            "ms",
            MetricDirection::Info,
            &[min_rtt],
        );
        UnifiedBenchReport {
            schema_version: SCHEMA_VERSION,
            suite: "remote".to_string(),
            timestamp_utc_ms: 1_700_000_000_000,
            environment: BenchEnvironment {
                version: "1.9.0".to_string(),
                git_commit: commit.to_string(),
                git_dirty: false,
                build_profile: "release".to_string(),
                local_host: HostEnvInfo {
                    os: "linux".to_string(),
                    arch: "x86_64".to_string(),
                    cpu_model: "TestCPU".to_string(),
                    cpu_cores: 8,
                    gpu: Some(GpuEnvInfo {
                        name: "RTX 2070".to_string(),
                        driver_version: "595.112.07".to_string(),
                    }),
                },
                remote_target: Some("g16".to_string()),
            },
            config: BenchRunConfig {
                rounds: 3,
                width: None,
                height: None,
                encoder_pref: None,
                duration_secs: Some(10),
                cursor_probes: Some(60),
                mtp_probes: Some(30),
                headless: Some(false),
                require_hw: true,
                host_ssh: Some("g16".to_string()),
            },
            path_check: PathCheckSummary {
                resolution: "2560x1440".to_string(),
                chroma: "4:4:4".to_string(),
                encoder: "hevc_nvenc".to_string(),
                decoder: "hevc-cuda".to_string(),
                hw_accel: true,
                mode: Some("sdl".to_string()),
                video_driver: Some("wayland".to_string()),
                renderer: Some("cuda-gl".to_string()),
                datagrams_enabled: Some(true),
            },
            gates: vec![BenchGateRow {
                name: "codec.hw_accel".to_string(),
                measured: "hevc_nvenc -> hevc-cuda".to_string(),
                threshold: "HW enc & dec".to_string(),
                passed: true,
            }],
            all_gates_passed: true,
            metrics,
            rounds: vec![],
            resources: BenchResourcesSummary::default(),
        }
    }

    #[test]
    fn metric_distribution_computes_odd_and_even_medians() {
        let odd = MetricDistribution::from_samples("ms", MetricDirection::LowerIsBetter, &[9.0, 2.0, 5.0])
            .unwrap();
        assert_eq!(odd.min, 2.0);
        assert_eq!(odd.median, 5.0);
        assert_eq!(odd.max, 9.0);

        let even = MetricDistribution::from_samples("ms", MetricDirection::LowerIsBetter, &[10.0, 2.0, 4.0, 6.0])
            .unwrap();
        assert_eq!(even.median, 5.0);
        assert!((even.mean - 5.5).abs() < 1e-9);
    }

    #[test]
    fn unified_report_roundtrips_json() {
        let r = sample_report("abcdef123456", 28.0, 12.0, 3.0);
        let json = serde_json::to_string(&r).unwrap();
        let back: UnifiedBenchReport = serde_json::from_str(&json).unwrap();
        assert_eq!(back.schema_version, SCHEMA_VERSION);
        assert_eq!(back.environment.git_commit, "abcdef123456");
        assert_eq!(back.metrics.get("mtp.p50_ms").unwrap().median, 28.0);
    }

    #[test]
    fn compare_reports_classifies_improvements_regressions_noise_and_warnings() {
        let base = sample_report("aaa111", 30.0, 20.0, 3.0);
        let mut cand = sample_report("bbb222", 24.0, 25.0, 12.0);
        cand.environment.local_host.gpu.as_mut().unwrap().driver_version = "595.200.00".to_string();
        cand.gates[0].passed = false;
        cand.all_gates_passed = false;

        // Add tiny jitter within noise floor (< 0.5ms and < 5%).
        let mut base = base;
        insert_metric(
            &mut base.metrics,
            "cursor_rtt.p50_ms",
            "ms",
            MetricDirection::LowerIsBetter,
            &[4.0],
        );
        insert_metric(
            &mut cand.metrics,
            "cursor_rtt.p50_ms",
            "ms",
            MetricDirection::LowerIsBetter,
            &[4.15],
        );

        let summary = compare_reports(&base, &cand).unwrap();
        assert_eq!(summary.improved_count, 1); // mtp.p50_ms 30 -> 24
        assert_eq!(summary.regressed_count, 1); // cpu_avg_pct 20 -> 25
        assert!(!summary.candidate_gates_passed);
        assert_eq!(summary.failed_gates.len(), 1);
        assert!(summary.warnings.iter().any(|w| w.contains("GPU or driver mismatch")));
        assert!(summary.warnings.iter().any(|w| w.contains("min_rtt drifted")));

        let cursor_row = summary
            .rows
            .iter()
            .find(|r| r.metric == "cursor_rtt.p50_ms")
            .unwrap();
        assert_eq!(cursor_row.verdict, CompareVerdict::Unchanged);
    }

    #[test]
    fn parse_bench_remote_json_stdout_handles_log_prefix_and_pure_json() {
        let rep = BenchRemoteReport {
            host_name: "g16".to_string(),
            peer: "10.100.50.102:9443".to_string(),
            resolution: "2560x1440".to_string(),
            chroma: "4:4:4".to_string(),
            encoder: "hevc_nvenc".to_string(),
            decoder: "hevc-cuda".to_string(),
            datagrams_enabled: true,
            mode: "sdl".to_string(),
            video_driver: "wayland".to_string(),
            renderer: "cuda-gl".to_string(),
            cursor_rtt: None,
            cursor_timeouts: 0,
            motion_to_photon: None,
            mtp_breakdown: None,
            mtp_timeouts: 0,
            mtp_skipped_reason: None,
            smoothness: crate::viewer::SmoothnessSummary {
                frames: 580,
                duration_secs: 10.0,
                avg_fps: 58.0,
                fps_5pct_low: 45.0,
                fps_1pct_low: 40.0,
                dt_p50_ms: 16.7,
                dt_p95_ms: 22.0,
                dt_p99_ms: 25.0,
                dt_max_ms: 27.0,
                jitter_p50_ms: 1.5,
                jitter_p95_ms: 8.0,
                jitter_max_ms: 12.0,
                stutter_gt25_pct: 0.5,
                stutter_gt33_pct: 0.0,
                stutter_gt50_pct: 0.0,
            },
            encode_ms: None,
            net_ms: None,
            decode_ms: None,
            decode_queue_ms: None,
            decode_exec_ms: None,
            present_ms: None,
            total_ms: None,
            active_jitter_ms: None,
            frames_received: 580,
            queue_overwrites: 0,
            seq_gap_dropped: 0,
            decode_errors: 0,
            video_bitrate_kbps: 650.0,
            quic_rtt_ms: 6.0,
            quic_min_rtt_ms: 2.9,
            quic_loss_pct: 0.0,
            quic_congestion_events: 0,
            ping_min_rtt_ms: Some(3.5),
            clock_offset_us: 1000,
            viewer_resources: ResourceSampleSummary::default(),
        };
        let raw_json = serde_json::to_string_pretty(&rep).unwrap();
        let with_logs = format!(
            "2026-12-16T00:00:00Z INFO localdesk::viewer: connected\n{raw_json}\nextra trailer line\n"
        );
        let parsed_pure = parse_bench_remote_json_stdout(&raw_json).unwrap();
        let parsed_prefixed = parse_bench_remote_json_stdout(&with_logs).unwrap();
        assert_eq!(parsed_pure.host_name, "g16");
        assert_eq!(parsed_prefixed.smoothness.frames, 580);
        assert!(parse_bench_remote_json_stdout("no json here").is_err());
    }
}
