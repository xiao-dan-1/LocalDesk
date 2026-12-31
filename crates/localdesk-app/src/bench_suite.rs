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
use crate::viewer::{BenchRemoteReport, LatencyPercentiles};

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

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(from = "GitFields", into = "GitFields")]
enum GitWorktreeState {
    Clean,
    Dirty,
    Unknown,
}

// Old schema-1 reports only carry git_dirty. Never let a legacy false
// override an explicit unknown state, or a clean label override a dirty flag.
#[derive(Serialize, Deserialize)]
struct GitFields {
    git_worktree_state: Option<String>,
    git_dirty: Option<bool>,
}

impl GitWorktreeState {
    fn parse(value: &str) -> Self {
        match value {
            "clean" => Self::Clean,
            "dirty" => Self::Dirty,
            _ => Self::Unknown,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::Dirty => "dirty",
            Self::Unknown => "unknown",
        }
    }
}

impl From<GitFields> for GitWorktreeState {
    fn from(fields: GitFields) -> Self {
        match (fields.git_worktree_state.as_deref(), fields.git_dirty) {
            (None, Some(false)) => Self::Clean,
            (None, Some(true)) | (Some("clean"), Some(true)) => Self::Dirty,
            (Some(state), _) => Self::parse(state),
            (None, None) => Self::Unknown,
        }
    }
}

impl From<GitWorktreeState> for GitFields {
    fn from(state: GitWorktreeState) -> Self {
        Self {
            git_worktree_state: Some(state.label().to_string()),
            git_dirty: Some(state != GitWorktreeState::Clean),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BenchEnvironment {
    pub version: String,
    pub git_commit: String,
    #[serde(flatten)]
    worktree: GitWorktreeState,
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
        let sorted = crate::statistics::sorted(&samples);
        let n = sorted.len();
        let median = crate::statistics::sorted_median(&sorted)?;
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
    pub timestamp_utc_ms: u64,
    pub environment: BenchEnvironment,
    pub config: BenchRunConfig,
    pub path_check: PathCheckSummary,
    pub gates: Vec<BenchGateRow>,
    pub all_gates_passed: bool,
    pub metrics: BTreeMap<String, MetricDistribution>,
    #[serde(flatten)]
    rounds: BenchRounds,
    pub resources: BenchResourcesSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "suite", content = "rounds", rename_all = "lowercase")]
enum BenchRounds {
    Remote(Vec<RemoteRound>),
    Local(Vec<VerifySuiteReport>),
}

impl BenchRounds {
    fn suite(&self) -> &'static str {
        match self {
            Self::Local(_) => "local",
            Self::Remote(_) => "remote",
        }
    }

    fn validate(&self, expected: usize) -> Result<()> {
        let count = match self {
            Self::Local(rows) => rows.len(),
            Self::Remote(rows) => {
                for (i, row) in rows.iter().enumerate() {
                    if row.round != i + 1 {
                        bail!("expected round {}, found round {}", i + 1, row.round);
                    }
                }
                rows.len()
            }
        };
        if expected == 0 || count != expected {
            bail!("expected {expected} round(s), found {count}");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RemoteRound {
    round: usize,
    report: BenchRemoteReport,
    host_resources: Option<ResourceSampleSummary>,
}

impl BenchGateRow {
    fn failure(&self) -> String {
        format!("{} ({} vs {})", self.name, self.measured, self.threshold)
    }
}

#[derive(Clone, Copy)]
enum Probe {
    CursorRtt,
    MotionToPhoton,
}

impl Probe {
    const ALL: [Self; 2] = [Self::CursorRtt, Self::MotionToPhoton];

    fn prefix(self) -> &'static str {
        match self {
            Self::CursorRtt => "cursor_rtt",
            Self::MotionToPhoton => "mtp",
        }
    }

    fn metrics(self) -> [String; 3] {
        ["p50_ms", "p95_ms", "p99_ms"].map(|stat| format!("{}.{stat}", self.prefix()))
    }

    fn requested(self, config: &BenchRunConfig) -> bool {
        match self {
            Self::CursorRtt => config.cursor_probes,
            Self::MotionToPhoton => config.mtp_probes,
        }
        .is_some_and(|count| count > 0)
    }

    fn samples(self, round: &BenchRemoteReport) -> Option<&LatencyPercentiles> {
        match self {
            Self::CursorRtt => round.cursor_rtt.as_ref(),
            Self::MotionToPhoton => round.motion_to_photon.as_ref(),
        }
        .filter(|p| p.count > 0)
    }

    fn gate(
        self,
        expected: usize,
        rounds: &[RemoteRound],
        metrics: &BTreeMap<String, MetricDistribution>,
    ) -> BenchGateRow {
        let missing_rounds: Vec<_> = rounds
            .iter()
            .enumerate()
            .filter(|(_, row)| self.samples(&row.report).is_none())
            .map(|(i, _)| i + 1)
            .collect();
        let missing_metrics: Vec<_> = self
            .metrics()
            .into_iter()
            .filter(|key| metrics.get(key).is_none_or(|d| d.samples.len() != expected))
            .collect();
        let covered = rounds.len() - missing_rounds.len();
        let mut measured = format!("{covered}/{expected} rounds with samples");
        if !missing_rounds.is_empty() {
            measured.push_str(&format!(", invalid rounds {missing_rounds:?}"));
        }
        if !missing_metrics.is_empty() {
            measured.push_str(&format!(", incomplete {}", missing_metrics.join(", ")));
        }
        BenchGateRow {
            name: format!("{}.coverage", self.prefix()),
            measured,
            threshold: ">= 1 sample and P50/P95/P99 per requested round".into(),
            passed: expected > 0
                && rounds.len() == expected
                && missing_rounds.is_empty()
                && missing_metrics.is_empty(),
        }
    }
}

impl BenchRunConfig {
    fn probe_gates(
        &self,
        rounds: &[RemoteRound],
        metrics: &BTreeMap<String, MetricDistribution>,
    ) -> Vec<(Probe, BenchGateRow)> {
        let mut gates: Vec<_> = Probe::ALL
            .into_iter()
            .filter(|probe| probe.requested(self))
            .map(|probe| (probe, probe.gate(self.rounds, rounds, metrics)))
            .collect();
        if Probe::MotionToPhoton.requested(self) {
            let (mut checked, mut changed) = (0, 0);
            for obs in rounds.iter().filter_map(|row| row.report.mtp_observations.as_ref()) {
                checked += obs.unchanged + obs.changed;
                changed += obs.changed;
            }
            if checked > 0 {
                gates.push((Probe::MotionToPhoton, BenchGateRow {
                    name: "mtp.followup".into(),
                    measured: format!("{changed}/{checked} observed probes changed color"),
                    threshold: "0 unexpected changes after first hit".into(),
                    passed: changed == 0,
                }));
            }
        }
        gates
    }
}

impl UnifiedBenchReport {
    fn failed_probes(&self) -> Vec<(Probe, BenchGateRow)> {
        let BenchRounds::Remote(rounds) = &self.rounds else {
            return Vec::new();
        };
        self.config
            .probe_gates(rounds, &self.metrics)
            .into_iter()
            .filter(|(_, gate)| !gate.passed)
            .collect()
    }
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
    pub comparison_complete: bool,
    pub candidate_gates_passed: bool,
    pub failed_gates: Vec<String>,
    pub improved_count: usize,
    pub regressed_count: usize,
    pub unchanged_count: usize,
    pub rows: Vec<CompareDiffRow>,
}

impl CompareSummary {
    fn fails_strict_check(&self) -> bool {
        !self.comparison_complete || !self.candidate_gates_passed || self.regressed_count > 0
    }
}

fn current_utc_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl BenchEnvironment {
    fn identity_gate(&self) -> BenchGateRow {
        let commit = self.git_commit.trim();
        BenchGateRow {
            name: "build.identity".to_string(),
            measured: format!("{} ({})", commit, self.worktree.label()),
            threshold: "known commit and clean worktree".to_string(),
            passed: self.worktree == GitWorktreeState::Clean
                && !commit.is_empty()
                && !commit.eq_ignore_ascii_case("unknown"),
        }
    }
}

fn build_environment(remote_target: Option<String>) -> BenchEnvironment {
    BenchEnvironment {
        version: env!("CARGO_PKG_VERSION").to_string(),
        git_commit: env!("LOCALDESK_GIT_COMMIT").to_string(),
        worktree: GitWorktreeState::parse(env!("LOCALDESK_GIT_WORKTREE_STATE")),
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
    let mut add = |key: &str, unit, get: fn(&ResourceSampleSummary) -> Option<f64>| {
        let values: Vec<_> = samples.iter().filter_map(|s| get(s)).collect();
        insert_metric(map, &format!("{prefix}.{key}"), unit, MetricDirection::LowerIsBetter, &values);
    };
    add("cpu_avg_pct", "%", |s| s.cpu_avg_pct);
    add("cpu_peak_pct", "%", |s| s.cpu_peak_pct);
    add("rss_peak_mib", "MiB", |s| s.rss_peak_mib);
    add("gpu_util_avg_pct", "%", |s| s.gpu_util_avg_pct);
    add("gpu_enc_avg_pct", "%", |s| s.gpu_enc_avg_pct);
    add("gpu_dec_avg_pct", "%", |s| s.gpu_dec_avg_pct);
    add("vram_peak_mib", "MiB", |s| s.vram_peak_mib);
    add("gpu_vram_total_used_peak_mib", "MiB", |s| s.gpu_vram_total_used_peak_mib);
}

fn median_opt(mut vals: Vec<f64>) -> Option<f64> {
    vals.retain(|x| x.is_finite());
    crate::statistics::median(&vals)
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

    let mut quality = |key: &str, unit, get| {
        insert_metric(&mut m, &format!("quality.{key}"), unit, MetricDirection::HigherIsBetter, &v(get));
    };
    quality("ssim_luma", "", |r| r.quality.ssim_luma);
    quality("psnr_rgb_db", "dB", |r| r.quality.psnr_rgb_db);
    quality("stroke_retention_pct", "%", |r| r.quality.stroke_retention_pct);
    quality("chroma_gain_444_vs_420_db", "dB", |r| r.quality.chroma_gain_db);

    for (prefix, pick_lat) in [
        ("steady_420", (|r: &VerifySuiteReport| &r.latency_420) as fn(&VerifySuiteReport) -> &verify::VerifyLatencySnapshot),
        ("steady_444", (|r: &VerifySuiteReport| &r.latency_444) as fn(&VerifySuiteReport) -> &verify::VerifyLatencySnapshot),
    ] {
        use MetricDirection::*;
        let mut add = |key: &str, unit, direction, get: fn(&verify::VerifyLatencySnapshot) -> f64| {
            let samples: Vec<_> = rounds.iter().map(|r| get(pick_lat(r))).collect();
            insert_metric(&mut m, &format!("{prefix}.{key}"), unit, direction, &samples);
        };
        add("fps", "fps", HigherIsBetter, |r| r.fps);
        add("encode_p50_ms", "ms", LowerIsBetter, |r| r.encode_p50_ms);
        add("encode_p95_ms", "ms", LowerIsBetter, |r| r.encode_p95_ms);
        add("decode_p50_ms", "ms", LowerIsBetter, |r| r.decode_p50_ms);
        add("decode_p95_ms", "ms", LowerIsBetter, |r| r.decode_p95_ms);
        add("total_p50_ms", "ms", LowerIsBetter, |r| r.total_p50_ms);
        add("total_p95_ms", "ms", LowerIsBetter, |r| r.total_p95_ms);
        add("jitter_p95_ms", "ms", LowerIsBetter, |r| r.jitter_p95_ms);
        add("bitrate_kbps", "kbps", Info, |r| r.bitrate_kbps);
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

fn collect_remote_metrics(rounds: &[RemoteRound]) -> BTreeMap<String, MetricDistribution> {
    let mut m = BTreeMap::new();
    let reports = || rounds.iter().map(|r| &r.report);
    let v = |f: fn(&BenchRemoteReport) -> f64| -> Vec<f64> { reports().map(f).collect() };
    let v_opt = |f: fn(&BenchRemoteReport) -> Option<f64>| -> Vec<f64> {
        reports().filter_map(f).collect()
    };

    for probe in Probe::ALL {
        let [p50, p95, p99] = probe.metrics();
        let mut add = |key: &str, stat: fn(&LatencyPercentiles) -> f64| {
            let values: Vec<_> = reports().filter_map(|r| probe.samples(r)).map(stat).collect();
            insert_metric(&mut m, key, "ms", MetricDirection::LowerIsBetter, &values);
        };
        add(&p50, |p| p.p50_ms);
        add(&p95, |p| p.p95_ms);
        add(&p99, |p| p.p99_ms);
    }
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

fn output_report(report: &UnifiedBenchReport, out: Option<&Path>, json: bool) -> Result<()> {
    if let Some(out_path) = out {
        write_json_out(out_path, report)?;
    }
    if json {
        println!("{}", serde_json::to_string_pretty(report)?);
    } else {
        print_unified_report(report);
        if let Some(out_path) = out {
            println!("Saved JSON report to {}", out_path.display());
        }
    }
    Ok(())
}

fn print_unified_report(report: &UnifiedBenchReport) {
    let env = &report.environment;
    let dirty_mark = match env.worktree {
        GitWorktreeState::Clean => "",
        GitWorktreeState::Dirty => "-dirty",
        GitWorktreeState::Unknown => "-unknown",
    };
    println!(
        "\n=== LocalDesk Unified Benchmark [{}] ({} rounds) ===",
        report.rounds.suite(),
        report.config.rounds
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
        "{:<34} | {:>10} | {:>10} | {:>10} | Unit",
        "Metric", "Min", "Median", "Max"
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
    let environment = build_environment(None);
    gates.push(environment.identity_gate());
    let all_gates_passed = gates.iter().all(|g| g.passed);

    let res_refs: Vec<&ResourceSampleSummary> =
        rounds.iter().map(|r| &r.steady_444_resources).collect();
    let metrics = collect_local_metrics(&rounds);
    let report = UnifiedBenchReport {
        schema_version: SCHEMA_VERSION,
        timestamp_utc_ms: current_utc_ms(),
        environment,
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
        resources: BenchResourcesSummary {
            local_process: Some(aggregate_resource_summaries(&res_refs)),
            viewer_process: None,
            remote_host: None,
        },
        rounds: BenchRounds::Local(rounds),
    };

    output_report(&report, opts.out.as_deref(), opts.json)?;

    if !report.all_gates_passed {
        bail!("localdesk bench local failed one or more gates");
    }
    Ok(())
}

fn parse_bench_remote_json_stdout(stdout: &[u8]) -> Result<BenchRemoteReport> {
    serde_json::from_slice(stdout).context("parse bench-remote JSON report")
}

fn run_with_token(cmd: &mut std::process::Command, token: Option<&str>) -> Result<std::process::Output> {
    use std::io::Write;
    use std::process::Stdio;

    if let Some(token) = token {
        localdesk_transport::validate_pairing_token(token)?;
        cmd.arg("--token-stdin").stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().context("spawn bench-remote")?;
    let sent = if let (Some(token), Some(mut stdin)) = (token, child.stdin.take()) {
        writeln!(stdin, "{token}")
    } else {
        Ok(())
    };
    let output = child.wait_with_output().context("wait for bench-remote")?;
    sent.context("write pairing token to bench-remote stdin")?;
    Ok(output)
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
        let out = run_with_token(&mut cmd, opts.token.as_deref())?;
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
        parse_bench_remote_json_stdout(&out.stdout)
    })
    .await
    .context("join bench-remote subprocess task")?
}

pub(crate) async fn run_bench_remote_suite(opts: BenchRemoteSuiteOptions) -> Result<()> {
    let total_rounds = opts.rounds.max(1);
    let mut rounds = Vec::with_capacity(total_rounds);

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
                    match tokio::task::spawn_blocking(move || {
                        sample_remote_host_resources_ssh(&target, probe_dur)
                    }).await {
                        Ok(Some(sample)) => Some(sample),
                        Ok(None) => {
                            eprintln!("host_ssh: no resource sample for round {}", idx + 1);
                            None
                        }
                        Err(error) => {
                            eprintln!("host_ssh: sampler failed in round {}: {error}", idx + 1);
                            None
                        }
                    }
                }
                None => None,
            }
        };
        let (round_res, host_res) =
            tokio::join!(run_bench_remote_round_subprocess(round_opts), host_probe_fut);
        let rep = round_res
            .with_context(|| format!("remote benchmark round {}/{total_rounds}", idx + 1))?;
        rounds.push(RemoteRound {
            round: idx + 1,
            report: rep,
            host_resources: host_res,
        });
    }

    let environment = build_environment(Some(format!(
        "{} ({})",
        rounds[0].report.host_name, opts.addr
    )));
    let report = remote_report(&opts, environment, rounds)?;
    output_report(&report, opts.out.as_deref(), opts.json)?;

    if !report.all_gates_passed {
        bail!("localdesk bench remote failed one or more gates");
    }
    Ok(())
}

fn remote_report(
    opts: &BenchRemoteSuiteOptions,
    environment: BenchEnvironment,
    rounds: Vec<RemoteRound>,
) -> Result<UnifiedBenchReport> {
    let first = &rounds.first().context("empty remote benchmark")?.report;
    let reports = || rounds.iter().map(|r| &r.report);
    let hw_all =
        reports().all(|r| is_hardware_encoder(&r.encoder) && is_hardware_decoder(&r.decoder));
    let total_dec_err: u64 = reports().map(|r| r.decode_errors).sum();
    let total_ow: u64 = reports().map(|r| r.queue_overwrites).sum();
    let max_loss = reports().map(|r| r.quic_loss_pct).fold(0.0_f64, f64::max);
    let min_frames = reports().map(|r| r.smoothness.frames).min().unwrap_or(0);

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
        measured: format!("viewer->host {max_loss:.2}%"),
        threshold: "<= 1.00%".to_string(),
        passed: max_loss <= 1.0,
    });
    let config = BenchRunConfig {
        rounds: opts.rounds.max(1),
        width: None,
        height: None,
        encoder_pref: None,
        duration_secs: Some(opts.duration_secs),
        cursor_probes: Some(opts.cursor_probes),
        mtp_probes: Some(opts.mtp_probes),
        headless: Some(opts.headless),
        require_hw: opts.require_hw,
        host_ssh: opts.host_ssh.clone(),
    };
    let viewer_refs: Vec<_> = rounds.iter().map(|r| &r.report.viewer_resources).collect();
    let host_refs: Vec<_> = rounds
        .iter()
        .filter_map(|r| r.host_resources.as_ref())
        .collect();
    if opts.host_ssh.is_some() {
        gates.push(BenchGateRow {
            name: "host_ssh.coverage".into(),
            measured: format!("{}/{} rounds", host_refs.len(), config.rounds),
            threshold: "all requested rounds".into(),
            passed: host_refs.len() == config.rounds && host_refs.len() == rounds.len(),
        });
    }
    let mut metrics = collect_remote_metrics(&rounds);
    insert_resource_metrics(&mut metrics, "resource.viewer", &viewer_refs);
    if !host_refs.is_empty() {
        insert_resource_metrics(&mut metrics, "resource.host", &host_refs);
    }
    gates.extend(
        config
            .probe_gates(&rounds, &metrics)
            .into_iter()
            .map(|(_, gate)| gate),
    );
    gates.push(environment.identity_gate());
    let all_gates_passed = gates.iter().all(|gate| gate.passed);

    Ok(UnifiedBenchReport {
        schema_version: SCHEMA_VERSION,
        timestamp_utc_ms: current_utc_ms(),
        environment,
        config,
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
        resources: BenchResourcesSummary {
            local_process: None,
            viewer_process: Some(aggregate_resource_summaries(&viewer_refs)),
            remote_host: (!host_refs.is_empty())
                .then(|| aggregate_resource_summaries(&host_refs)),
        },
        rounds: BenchRounds::Remote(rounds),
    })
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
    metric: &str,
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
    let significant = if metric == "quality.ssim_luma" {
        abs_delta >= 0.002
    } else {
        abs_delta >= abs_noise_floor(unit) && rel_ok
    };
    if !significant {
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
    if baseline.rounds.suite() != candidate.rounds.suite() {
        bail!(
            "cannot compare different benchmark suites ({} vs {})",
            baseline.rounds.suite(),
            candidate.rounds.suite()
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
    for (side, env) in [("baseline", be), ("candidate", ce)] {
        let gate = env.identity_gate();
        if !gate.passed {
            bail!("{side}: {}", gate.failure());
        }
    }
    let bp = &baseline.path_check;
    let cp = &candidate.path_check;
    let mut compatible = true;
    if bp.resolution != cp.resolution || bp.chroma != cp.chroma {
        compatible = false;
        warnings.push(format!(
            "stream geometry/chroma mismatch: {} {} vs {} {}",
            bp.resolution, bp.chroma, cp.resolution, cp.chroma
        ));
    }
    if bp.encoder != cp.encoder
        || bp.decoder != cp.decoder
        || bp.mode != cp.mode
        || bp.renderer != cp.renderer
        || bp.video_driver != cp.video_driver
        || bp.hw_accel != cp.hw_accel
        || bp.datagrams_enabled != cp.datagrams_enabled
        || baseline.config.headless != candidate.config.headless
        || baseline.config.cursor_probes != candidate.config.cursor_probes
        || baseline.config.mtp_probes != candidate.config.mtp_probes
    {
        compatible = false;
        warnings.push(format!(
            "pipeline path or probe settings mismatch: [{} -> {} {:?}/{:?}] vs [{} -> {} {:?}/{:?}]",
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

    // Schema 1 reports written before coverage gates can claim success with no samples.
    let baseline_missing = baseline.failed_probes();
    let candidate_missing = candidate.failed_probes();
    let mut incomplete = Vec::new();
    for (side, missing) in [
        ("baseline", &baseline_missing),
        ("candidate", &candidate_missing),
    ] {
        for (probe, gate) in missing {
            warnings.push(format!("{side}: {}", gate.failure()));
            incomplete.push(format!("{}.", probe.prefix()));
        }
    }
    let mut failed_gates: Vec<_> = candidate
        .gates
        .iter()
        .filter(|g| {
            !g.passed
                && !candidate_missing
                    .iter()
                    .any(|(_, missing)| g.name == missing.name)
        })
        .chain(candidate_missing.iter().map(|(_, gate)| gate))
        .map(BenchGateRow::failure)
        .collect();
    let mut valid_rounds = true;
    if let Err(e) = baseline.rounds.validate(baseline.config.rounds) {
        warnings.push(format!("baseline: {e}"));
        valid_rounds = false;
    }
    if let Err(e) = candidate.rounds.validate(candidate.config.rounds) {
        warnings.push(format!("candidate: {e}"));
        failed_gates.push(format!("rounds.coverage ({e})"));
        valid_rounds = false;
    }
    let mut comparison_complete = compatible && valid_rounds && incomplete.is_empty();
    let mut rows = Vec::new();
    let mut improved_count = 0usize;
    let mut regressed_count = 0usize;
    let mut unchanged_count = 0usize;

    for (name, base_d) in &baseline.metrics {
        if !valid_rounds || incomplete.iter().any(|prefix| name.starts_with(prefix)) {
            continue;
        }
        let Some(cand_d) = candidate.metrics.get(name) else {
            warnings.push(format!("candidate missing baseline metric {name}"));
            comparison_complete &= base_d.direction == MetricDirection::Info;
            continue;
        };
        if base_d.samples.is_empty()
            || cand_d.samples.is_empty()
            || base_d.unit != cand_d.unit
            || base_d.direction != cand_d.direction
        {
            warnings.push(format!("incompatible or empty metric {name}"));
            comparison_complete &= base_d.direction == MetricDirection::Info;
            continue;
        }
        let delta = cand_d.median - base_d.median;
        let delta_pct = (base_d.median.abs() > 1e-9).then(|| delta * 100.0 / base_d.median);
        let verdict = classify_diff(name, cand_d.direction, &cand_d.unit, base_d.median, cand_d.median);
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

    if valid_rounds
        && !rows
            .iter()
            .any(|row| row.direction != MetricDirection::Info)
    {
        warnings.push("no comparable metrics for a regression check".to_string());
        comparison_complete = false;
    }

    Ok(CompareSummary {
        suite: candidate.rounds.suite().to_string(),
        baseline_commit: baseline.environment.git_commit.clone(),
        candidate_commit: candidate.environment.git_commit.clone(),
        warnings,
        comparison_complete,
        candidate_gates_passed: candidate.all_gates_passed && failed_gates.is_empty(),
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
            "{:<34} | {:>10} | {:>10} | {:>10} | {:>8} | Verdict",
            "Metric", "BaseMed", "CandMed", "Delta", "Delta%"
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
            "SUMMARY: improved={} regressed={} unchanged_or_info={} | comparison_complete={} candidate_gates_passed={}\n",
            summary.improved_count,
            summary.regressed_count,
            summary.unchanged_count,
            summary.comparison_complete,
            summary.candidate_gates_passed
        );
    }

    if opts.fail_on_regression && summary.fails_strict_check() {
        bail!(
            "benchmark comparison failed: {} regression(s), comparison_complete={}, candidate_gates_passed={}",
            summary.regressed_count,
            summary.comparison_complete,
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
        let (opts, environment, rounds) = sample_run(commit, mtp_med, cpu_med, min_rtt);
        remote_report(&opts, environment, rounds).unwrap()
    }

    fn sample_run(
        commit: &str,
        mtp_med: f64,
        cpu_med: f64,
        min_rtt: f64,
    ) -> (BenchRemoteSuiteOptions, BenchEnvironment, Vec<RemoteRound>) {
        let mut raw = remote_fixture();
        raw.motion_to_photon = Some(LatencyPercentiles {
            count: 30,
            p50_ms: mtp_med,
            p95_ms: 40.0,
            p99_ms: 45.0,
            max_ms: 50.0,
        });
        raw.cursor_rtt = Some(LatencyPercentiles {
            count: 60,
            p50_ms: 4.0,
            p95_ms: 8.0,
            p99_ms: 10.0,
            max_ms: 12.0,
        });
        raw.viewer_resources.cpu_avg_pct = Some(cpu_med);
        raw.quic_min_rtt_ms = min_rtt;
        let rounds = (1..=3)
            .map(|round| RemoteRound {
                round,
                report: raw.clone(),
                host_resources: None,
            })
            .collect();
        let opts = BenchRemoteSuiteOptions {
            addr: "127.0.0.1:9443".parse().unwrap(),
            fingerprint: None,
            token: None,
            duration_secs: 10,
            cursor_probes: 60,
            mtp_probes: 30,
            headless: false,
            rounds: 3,
            require_hw: true,
            host_ssh: None,
            out: None,
            json: true,
        };
        let environment = BenchEnvironment {
            version: "1.9.0".to_string(),
            git_commit: commit.to_string(),
            worktree: GitWorktreeState::Clean,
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
        };
        (opts, environment, rounds)
    }

    #[test]
    fn every_requested_probe_needs_a_sample_in_each_round() {
        let (opts, env, mut rounds) = sample_run("test", 30.0, 20.0, 3.0);
        rounds[0].report.motion_to_photon = None;
        rounds[1].report.cursor_rtt.as_mut().unwrap().count = 0;
        let report = remote_report(&opts, env, rounds).unwrap();
        assert!(!report.all_gates_passed);
        for probe in Probe::ALL {
            let gate = report
                .gates
                .iter()
                .find(|g| g.name == format!("{}.coverage", probe.prefix()))
                .unwrap();
            assert!(!gate.passed);
            assert!(gate.measured.contains("2/3"));
            for metric in probe.metrics() {
                assert_eq!(report.metrics[&metric].samples.len(), 2);
            }
        }
        let summary = compare_reports(&report, &report).unwrap();
        assert_eq!(summary.failed_gates.len(), 2);
        assert!(!summary.comparison_complete);
        assert_eq!(summary.regressed_count, 0);
        assert!(summary.fails_strict_check());
    }

    #[test]
    fn a_late_change_invalidates_the_probe_even_if_first_hit_was_fast() {
        let (opts, env, mut rounds) = sample_run("test", 30.0, 20.0, 3.0);
        let evidence = rounds[0].report.mtp_observations.get_or_insert_default();
        evidence.no_followup = 1;
        assert!(remote_report(&opts, env.clone(), rounds.clone()).unwrap().all_gates_passed);
        rounds[1].report.mtp_observations.get_or_insert_default().changed = 1;
        let report = remote_report(&opts, env, rounds).unwrap();
        assert!(!report.all_gates_passed);
        assert_eq!(report.failed_probes().len(), 1);
        assert!(compare_reports(&report, &report).unwrap().fails_strict_check());
    }

    #[test]
    fn disabled_probes_and_partial_timeouts_do_not_fail_coverage() {
        let (mut opts, env, mut rounds) = sample_run("test", 30.0, 20.0, 3.0);
        opts.mtp_probes = 0;
        for row in &mut rounds {
            row.report.motion_to_photon = None;
            row.report.cursor_rtt.as_mut().unwrap().count = 1;
            row.report.cursor_timeouts = opts.cursor_probes - 1;
        }
        let report = remote_report(&opts, env, rounds).unwrap();
        assert!(report.all_gates_passed);
        assert!(!report.gates.iter().any(|g| g.name == "mtp.coverage"));
        assert!(report.gates.iter().any(|g| g.name == "cursor_rtt.coverage"));
        assert!(!compare_reports(&report, &report)
            .unwrap()
            .fails_strict_check());

        let base = sample_report("base", 30.0, 20.0, 3.0);
        let summary = compare_reports(&base, &report).unwrap();
        assert!(summary.candidate_gates_passed);
        assert!(!summary.comparison_complete);
        assert!(summary.fails_strict_check());
    }

    #[test]
    fn compare_rechecks_both_reports_even_if_legacy_gates_passed() {
        let base = sample_report("base", 30.0, 20.0, 3.0);
        let mut legacy = base.clone();
        legacy.gates.retain(|g| !g.name.ends_with(".coverage"));
        let BenchRounds::Remote(rounds) = &mut legacy.rounds else {
            panic!("expected remote benchmark rounds")
        };
        rounds[1].report.motion_to_photon = None;
        legacy
            .metrics
            .get_mut("cursor_rtt.p95_ms")
            .unwrap()
            .samples
            .pop();
        assert!(legacy.all_gates_passed);
        for (a, b, gates_passed) in [(&base, &legacy, false), (&legacy, &base, true)] {
            let result = compare_reports(a, b).unwrap();
            assert!(!result.comparison_complete);
            assert_eq!(result.candidate_gates_passed, gates_passed);
            assert!(result.fails_strict_check());
            assert_eq!(result.regressed_count, 0);
            assert!(result
                .rows
                .iter()
                .all(|r| !r.metric.starts_with("mtp.") && !r.metric.starts_with("cursor_rtt.")));
            assert!(result
                .warnings
                .iter()
                .any(|w| w.contains("cursor_rtt.p95_ms")));
            assert!(result
                .warnings
                .iter()
                .any(|w| w.contains("invalid rounds [2]")));
        }
    }

    #[test]
    fn strict_comparison_requires_decision_metrics_but_not_info_metrics() {
        let base = sample_report("base", 30.0, 20.0, 3.0);
        let mut candidate = base.clone();
        candidate.metrics.remove("network.quic_min_rtt_ms");
        let info_only = compare_reports(&base, &candidate).unwrap();
        assert!(!info_only.warnings.is_empty());
        assert!(!info_only.fails_strict_check());
        candidate.metrics.remove("smoothness.fps_1pct_low");
        let result = compare_reports(&base, &candidate).unwrap();
        assert!(!result.comparison_complete);
        assert_eq!(result.regressed_count, 0);
        assert!(result.fails_strict_check());
    }

    #[test]
    fn disabling_probes_still_requires_complete_rounds_and_comparable_metrics() {
        let (mut opts, env, mut rounds) = sample_run("test", 30.0, 20.0, 3.0);
        opts.cursor_probes = 0;
        opts.mtp_probes = 0;
        for row in &mut rounds {
            row.report.cursor_rtt = None;
            row.report.motion_to_photon = None;
        }
        let base = remote_report(&opts, env, rounds).unwrap();
        assert!(!compare_reports(&base, &base).unwrap().fails_strict_check());
        let mut broken = base.clone();
        let BenchRounds::Remote(rows) = &mut broken.rounds else {
            panic!("expected remote benchmark rounds")
        };
        rows[1].round = 1;
        for (before, after) in [(&base, &broken), (&broken, &base)] {
            let result = compare_reports(before, after).unwrap();
            assert!(result.fails_strict_check());
            assert!(!result.comparison_complete);
            assert!(result.rows.is_empty());
        }
        let mut missing = base.clone();
        missing.config.rounds += 1;
        assert!(compare_reports(&missing, &missing)
            .unwrap()
            .fails_strict_check());
        let mut info_only = base;
        info_only
            .metrics
            .retain(|_, metric| metric.direction == MetricDirection::Info);
        assert!(compare_reports(&info_only, &info_only)
            .unwrap()
            .fails_strict_check());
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
    fn worktree_states_and_legacy_reports_fail_closed() {
        let report = sample_report("abcdef123456", 28.0, 12.0, 3.0);
        for (label, state) in [
            ("clean", GitWorktreeState::Clean),
            ("dirty", GitWorktreeState::Dirty),
            ("unknown", GitWorktreeState::Unknown),
            ("invalid", GitWorktreeState::Unknown),
        ] {
            assert_eq!(GitWorktreeState::parse(label), state);
            let mut current = report.clone();
            current.environment.worktree = state;
            let mut json = serde_json::to_value(&current).unwrap();
            let back: UnifiedBenchReport = serde_json::from_value(json.clone()).unwrap();
            assert_eq!(back.environment.worktree, state);
            let env = json["environment"].as_object_mut().unwrap();
            assert_eq!(env["git_dirty"], state != GitWorktreeState::Clean);
            env.remove("git_worktree_state");
            let old: UnifiedBenchReport = serde_json::from_value(json.clone()).unwrap();
            assert_eq!(
                old.environment.identity_gate().passed,
                state == GitWorktreeState::Clean
            );
            json["environment"]
                .as_object_mut()
                .unwrap()
                .remove("git_dirty");
            let missing: UnifiedBenchReport = serde_json::from_value(json).unwrap();
            assert!(!missing.environment.identity_gate().passed);
        }
    }

    #[test]
    fn compare_rejects_dirty_or_unknown_on_either_side() {
        let clean = sample_report("abcdef123456", 28.0, 12.0, 3.0);
        for (state, commit) in [
            (GitWorktreeState::Dirty, "abcdef123456"),
            (GitWorktreeState::Unknown, "abcdef123456"),
            (GitWorktreeState::Clean, "unknown"),
        ] {
            let (opts, mut env, rounds) = sample_run(commit, 28.0, 12.0, 3.0);
            env.worktree = state;
            let mut invalid = remote_report(&opts, env, rounds).unwrap();
            assert!(!invalid.all_gates_passed);
            invalid.all_gates_passed = true;
            assert!(compare_reports(&invalid, &clean).is_err());
            assert!(compare_reports(&clean, &invalid).is_err());
        }
    }

    #[test]
    fn unified_report_roundtrips_json() {
        let r = sample_report("abcdef123456", 28.0, 12.0, 3.0);
        let json = serde_json::to_string(&r).unwrap();
        let back: UnifiedBenchReport = serde_json::from_str(&json).unwrap();
        assert_eq!(back.schema_version, SCHEMA_VERSION);
        assert_eq!(back.environment.git_commit, "abcdef123456");
        assert_eq!(back.metrics.get("mtp.p50_ms").unwrap().median, 28.0);
        let mut wrong_suite = serde_json::to_value(r).unwrap();
        assert_eq!(wrong_suite["suite"], "remote");
        wrong_suite["suite"] = "local".into();
        assert!(serde_json::from_value::<UnifiedBenchReport>(wrong_suite).is_err());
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
            &[4.0; 3],
        );
        insert_metric(
            &mut cand.metrics,
            "cursor_rtt.p50_ms",
            "ms",
            MetricDirection::LowerIsBetter,
            &[4.15; 3],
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
    fn ssim_near_perfect_regression_is_significant() {
        let verdict = classify_diff("quality.ssim_luma", MetricDirection::HigherIsBetter, "", 0.9999, 0.9601);
        assert_eq!(verdict, CompareVerdict::Regressed);
    }

    #[test]
    fn ssim_noise_and_absolute_boundary_are_distinct() {
        let verdict = |v| classify_diff("quality.ssim_luma", MetricDirection::HigherIsBetter, "", 0.98, v);
        assert_eq!(verdict(0.9819), CompareVerdict::Unchanged);
        assert_eq!(verdict(0.982), CompareVerdict::Improved);
    }

    #[test]
    fn requested_ssh_needs_every_round() {
        let (mut opts, env, mut rounds) = sample_run("aaa111", 30.0, 20.0, 3.0);
        opts.host_ssh = Some("fixture".into());
        rounds[0].host_resources = Some(rounds[0].report.viewer_resources.clone());
        let report = remote_report(&opts, env, rounds).unwrap();
        assert!(!report.all_gates_passed);
        assert!(report.gates.iter().any(|g| g.name == "host_ssh.coverage" && !g.passed));
    }

    #[test]
    fn loss_direction_is_explicit() {
        let report = sample_report("aaa111", 30.0, 20.0, 3.0);
        assert!(report.gates.iter().any(|g| g.name == "network.quic_loss_max"
            && g.measured.contains("viewer->host")));
    }

    #[cfg(unix)]
    #[test]
    fn child_receives_only_stdin_flag_in_argv() {
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", r#"read -r value && test "$value" = fixture && test "$#" = 1 && test "$1" = --token-stdin"#, "child"]);
        assert!(run_with_token(&mut cmd, Some("fixture")).unwrap().status.success());
    }

    #[test]
    fn child_rejects_multiple_lines_before_spawning() {
        let mut cmd = std::process::Command::new("unused");
        assert!(run_with_token(&mut cmd, Some("one\ntwo")).is_err());
        assert_eq!(cmd.get_args().count(), 0);
    }

    fn incompatible(edit: impl FnOnce(&mut UnifiedBenchReport)) {
        let base = sample_report("aaa111", 30.0, 20.0, 3.0);
        let mut candidate = base.clone();
        edit(&mut candidate);
        let summary = compare_reports(&base, &candidate).unwrap();
        assert!(!summary.comparison_complete);
        assert!(summary.fails_strict_check());
    }

    #[test]
    fn incompatible_resolution_fails_strict_compare() {
        incompatible(|r| r.path_check.resolution.push_str("-changed"));
    }

    #[test]
    fn incompatible_chroma_fails_strict_compare() {
        incompatible(|r| r.path_check.chroma.push_str("-changed"));
    }

    #[test]
    fn incompatible_encoder_fails_strict_compare() {
        incompatible(|r| r.path_check.encoder.push_str("-changed"));
    }

    #[test]
    fn incompatible_decoder_fails_strict_compare() {
        incompatible(|r| r.path_check.decoder.push_str("-changed"));
    }

    #[test]
    fn incompatible_mode_fails_strict_compare() {
        incompatible(|r| r.path_check.mode = Some("changed".into()));
    }

    #[test]
    fn incompatible_renderer_fails_strict_compare() {
        incompatible(|r| r.path_check.renderer = Some("changed".into()));
    }

    #[test]
    fn incompatible_video_driver_fails_strict_compare() {
        incompatible(|r| r.path_check.video_driver = Some("changed".into()));
    }

    #[test]
    fn incompatible_cursor_probes_fails_strict_compare() {
        incompatible(|r| r.config.cursor_probes = Some(777));
    }

    #[test]
    fn incompatible_mtp_probes_fails_strict_compare() {
        incompatible(|r| r.config.mtp_probes = Some(777));
    }

    fn remote_fixture() -> BenchRemoteReport {
        BenchRemoteReport {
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
            mtp_observations: None,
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
        }
    }

    #[test]
    fn bench_remote_stdout_must_be_one_json_report() {
        let json = serde_json::to_string_pretty(&remote_fixture()).unwrap();
        let output = format!("{json}\n");
        let report = parse_bench_remote_json_stdout(output.as_bytes()).unwrap();
        assert_eq!(report.host_name, "g16");
        assert_eq!(report.smoothness.frames, 580);
        for polluted in [
            format!("INFO connected\n{json}"),
            format!("{json}\ntrailing log"),
            format!("{json}\n{json}"),
            String::new(),
        ] {
            assert!(parse_bench_remote_json_stdout(polluted.as_bytes()).is_err());
        }
    }
}
