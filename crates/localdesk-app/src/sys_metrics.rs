use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct GpuEnvInfo {
    pub name: String,
    pub driver_version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct HostEnvInfo {
    pub os: String,
    pub arch: String,
    pub cpu_model: String,
    pub cpu_cores: usize,
    pub gpu: Option<GpuEnvInfo>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub(crate) struct ResourceSampleSummary {
    pub sample_count: usize,
    pub elapsed_secs: f64,
    pub cpu_avg_pct: Option<f64>,
    pub cpu_peak_pct: Option<f64>,
    pub rss_avg_mib: Option<f64>,
    pub rss_peak_mib: Option<f64>,
    pub gpu_util_avg_pct: Option<f64>,
    pub gpu_util_peak_pct: Option<f64>,
    pub gpu_enc_avg_pct: Option<f64>,
    pub gpu_enc_peak_pct: Option<f64>,
    pub gpu_dec_avg_pct: Option<f64>,
    pub gpu_dec_peak_pct: Option<f64>,
    pub vram_avg_mib: Option<f64>,
    pub vram_peak_mib: Option<f64>,
    pub gpu_vram_total_used_peak_mib: Option<f64>,
}

#[derive(Debug, Clone, Copy, Default)]
struct GpuSample {
    gpu_util_pct: Option<f64>,
    enc_util_pct: Option<f64>,
    dec_util_pct: Option<f64>,
    total_vram_used_mib: Option<f64>,
    pid_vram_mib: Option<f64>,
}

#[derive(Default)]
struct ResourceAccumulator {
    cpu_samples: Vec<f64>,
    rss_samples: Vec<f64>,
    rss_hwm_mib: Option<f64>,
    gpu_util_samples: Vec<f64>,
    gpu_enc_samples: Vec<f64>,
    gpu_dec_samples: Vec<f64>,
    pid_vram_samples: Vec<f64>,
    total_vram_samples: Vec<f64>,
    ticks: usize,
}

impl ResourceAccumulator {
    fn push(
        &mut self,
        cpu_pct: Option<f64>,
        rss_mib: Option<f64>,
        hwm_mib: Option<f64>,
        gpu: GpuSample,
    ) {
        self.ticks += 1;
        if let Some(v) = cpu_pct.filter(|v| v.is_finite() && *v >= 0.0) {
            self.cpu_samples.push(v);
        }
        if let Some(v) = rss_mib.filter(|v| v.is_finite() && *v >= 0.0) {
            self.rss_samples.push(v);
        }
        if let Some(h) = hwm_mib.filter(|v| v.is_finite() && *v >= 0.0) {
            self.rss_hwm_mib = Some(self.rss_hwm_mib.map_or(h, |prev| prev.max(h)));
        }
        if let Some(v) = gpu.gpu_util_pct {
            self.gpu_util_samples.push(v);
        }
        if let Some(v) = gpu.enc_util_pct {
            self.gpu_enc_samples.push(v);
        }
        if let Some(v) = gpu.dec_util_pct {
            self.gpu_dec_samples.push(v);
        }
        if let Some(v) = gpu.pid_vram_mib {
            self.pid_vram_samples.push(v);
        }
        if let Some(v) = gpu.total_vram_used_mib {
            self.total_vram_samples.push(v);
        }
    }

    fn finish(self, elapsed_secs: f64) -> ResourceSampleSummary {
        let (cpu_avg_pct, cpu_peak_pct) = avg_peak(&self.cpu_samples);
        let (rss_avg_mib, rss_sample_peak) = avg_peak(&self.rss_samples);
        let rss_peak_mib = match (rss_sample_peak, self.rss_hwm_mib) {
            (Some(s), Some(h)) => Some(s.max(h)),
            (Some(s), None) => Some(s),
            (None, Some(h)) => Some(h),
            (None, None) => None,
        };
        let (gpu_util_avg_pct, gpu_util_peak_pct) = avg_peak(&self.gpu_util_samples);
        let (gpu_enc_avg_pct, gpu_enc_peak_pct) = avg_peak(&self.gpu_enc_samples);
        let (gpu_dec_avg_pct, gpu_dec_peak_pct) = avg_peak(&self.gpu_dec_samples);
        let (vram_avg_mib, vram_peak_mib) = avg_peak(&self.pid_vram_samples);
        let (_, gpu_vram_total_used_peak_mib) = avg_peak(&self.total_vram_samples);
        ResourceSampleSummary {
            sample_count: self.ticks,
            elapsed_secs,
            cpu_avg_pct,
            cpu_peak_pct,
            rss_avg_mib,
            rss_peak_mib,
            gpu_util_avg_pct,
            gpu_util_peak_pct,
            gpu_enc_avg_pct,
            gpu_enc_peak_pct,
            gpu_dec_avg_pct,
            gpu_dec_peak_pct,
            vram_avg_mib,
            vram_peak_mib,
            gpu_vram_total_used_peak_mib,
        }
    }
}

fn avg_peak(vals: &[f64]) -> (Option<f64>, Option<f64>) {
    if vals.is_empty() {
        return (None, None);
    }
    let sum: f64 = vals.iter().copied().sum();
    let peak = vals.iter().copied().fold(0.0_f64, f64::max);
    (Some(sum / vals.len() as f64), Some(peak))
}

pub(crate) fn collect_host_env() -> HostEnvInfo {
    HostEnvInfo {
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        cpu_model: read_cpu_model(),
        cpu_cores: std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1),
        gpu: query_nvidia_gpu_env(),
    }
}

fn read_cpu_model() -> String {
    #[cfg(target_os = "linux")]
    {
        if let Ok(text) = std::fs::read_to_string("/proc/cpuinfo") {
            if let Some(model) = parse_linux_cpuinfo_model(&text) {
                return model;
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(val) = std::env::var("PROCESSOR_IDENTIFIER") {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    "unknown".to_string()
}

#[cfg(any(target_os = "linux", test))]
fn parse_linux_cpuinfo_model(contents: &str) -> Option<String> {
    for line in contents.lines() {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            if key.eq_ignore_ascii_case("model name") || key.eq_ignore_ascii_case("Hardware") {
                let model = v.trim();
                if !model.is_empty() {
                    return Some(model.to_string());
                }
            }
        }
    }
    None
}

fn parse_nvidia_env_csv(stdout: &str) -> Option<GpuEnvInfo> {
    let first = stdout.lines().map(str::trim).find(|l| !l.is_empty())?;
    let (name, driver) = first.split_once(',')?;
    let name = name.trim();
    let driver = driver.trim();
    if name.is_empty() || driver.is_empty() {
        return None;
    }
    Some(GpuEnvInfo {
        name: name.to_string(),
        driver_version: driver.to_string(),
    })
}

fn query_nvidia_gpu_env() -> Option<GpuEnvInfo> {
    let out = Command::new("nvidia-smi")
        .args([
            "--query-gpu=name,driver_version",
            "--format=csv,noheader",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_nvidia_env_csv(&String::from_utf8_lossy(&out.stdout))
}

fn parse_nvidia_metric(raw: &str) -> Option<f64> {
    let s = raw.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("[N/A]") || s.eq_ignore_ascii_case("N/A") {
        return None;
    }
    s.parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0)
}

fn parse_nvidia_gpu_sample_csv(stdout: &str) -> Option<(Option<f64>, Option<f64>, Option<f64>, Option<f64>)> {
    let line = stdout.lines().map(str::trim).find(|l| !l.is_empty())?;
    let parts: Vec<&str> = line.split(',').collect();
    if parts.len() < 4 {
        return None;
    }
    Some((
        parse_nvidia_metric(parts[0]),
        parse_nvidia_metric(parts[1]),
        parse_nvidia_metric(parts[2]),
        parse_nvidia_metric(parts[3]),
    ))
}

fn parse_nvidia_pid_vram_csv(stdout: &str, target_pid: u32) -> Option<f64> {
    let mut best: Option<f64> = None;
    for line in stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let mut parts = line.split(',');
        let Some(pid_raw) = parts.next() else {
            continue;
        };
        let Some(mem_raw) = parts.next() else {
            continue;
        };
        let Ok(pid) = pid_raw.trim().parse::<u32>() else {
            continue;
        };
        if pid == target_pid {
            if let Some(mib) = parse_nvidia_metric(mem_raw) {
                best = Some(best.map_or(mib, |prev| prev.max(mib)));
            }
        }
    }
    best
}

fn sample_local_gpu(target_pid: u32) -> GpuSample {
    let mut sample = GpuSample::default();
    if let Ok(out) = Command::new("nvidia-smi")
        .args([
            "--query-gpu=utilization.gpu,utilization.encoder,utilization.decoder,memory.used",
            "--format=csv,noheader,nounits",
        ])
        .output()
    {
        if out.status.success() {
            if let Some((gpu, enc, dec, vram)) =
                parse_nvidia_gpu_sample_csv(&String::from_utf8_lossy(&out.stdout))
            {
                sample.gpu_util_pct = gpu;
                sample.enc_util_pct = enc;
                sample.dec_util_pct = dec;
                sample.total_vram_used_mib = vram;
            }
        }
    }

    for query in [
        "--query-compute-apps=pid,used_memory",
        "--query-graphics-apps=pid,used_memory",
    ] {
        if let Ok(out) = Command::new("nvidia-smi")
            .args([query, "--format=csv,noheader,nounits"])
            .output()
        {
            if out.status.success() {
                if let Some(mib) =
                    parse_nvidia_pid_vram_csv(&String::from_utf8_lossy(&out.stdout), target_pid)
                {
                    sample.pid_vram_mib =
                        Some(sample.pid_vram_mib.map_or(mib, |prev| prev.max(mib)));
                }
            }
        }
    }
    sample
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_stat_ticks(contents: &str) -> Option<u64> {
    let rparen = contents.rfind(')')?;
    let after = contents.get(rparen + 1..)?.trim();
    let fields: Vec<&str> = after.split_whitespace().collect();
    // Fields after `comm)`: [0]=state, [11]=utime (field 14), [12]=stime (field 15)
    let utime = fields.get(11)?.parse::<u64>().ok()?;
    let stime = fields.get(12)?.parse::<u64>().ok()?;
    Some(utime.saturating_add(stime))
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_status_kib(contents: &str, key: &str) -> Option<f64> {
    for line in contents.lines() {
        let Some(rest) = line.strip_prefix(key) else {
            continue;
        };
        let num_str = rest.split_whitespace().next()?;
        if let Ok(kib) = num_str.parse::<f64>() {
            return Some(kib / 1024.0);
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn linux_clk_tck() -> f64 {
    const SC_CLK_TCK: std::ffi::c_int = 2;
    extern "C" {
        fn sysconf(name: std::ffi::c_int) -> std::ffi::c_long;
    }
    // SAFETY: `sysconf(_SC_CLK_TCK)` is a thread-safe POSIX query taking an integer constant.
    let val = unsafe { sysconf(SC_CLK_TCK) };
    if val > 0 {
        val as f64
    } else {
        100.0
    }
}

#[cfg(target_os = "linux")]
fn read_process_cpu_and_rss() -> (Option<f64>, Option<f64>, Option<f64>) {
    let cpu_secs = std::fs::read_to_string("/proc/self/stat")
        .ok()
        .and_then(|s| parse_proc_stat_ticks(&s))
        .map(|ticks| ticks as f64 / linux_clk_tck());
    let status = std::fs::read_to_string("/proc/self/status").ok();
    let rss_mib = status
        .as_deref()
        .and_then(|s| parse_proc_status_kib(s, "VmRSS:"));
    let hwm_mib = status
        .as_deref()
        .and_then(|s| parse_proc_status_kib(s, "VmHWM:"));
    (cpu_secs, rss_mib, hwm_mib)
}

#[cfg(target_os = "windows")]
fn read_process_cpu_and_rss() -> (Option<f64>, Option<f64>, Option<f64>) {
    #[repr(C)]
    struct FileTime {
        dw_low_date_time: u32,
        dw_high_date_time: u32,
    }
    #[repr(C)]
    struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn GetProcessTimes(
            h_process: isize,
            lp_creation_time: *mut FileTime,
            lp_exit_time: *mut FileTime,
            lp_kernel_time: *mut FileTime,
            lp_user_time: *mut FileTime,
        ) -> i32;
    }
    #[link(name = "psapi")]
    extern "system" {
        fn GetProcessMemoryInfo(
            process: isize,
            ppsmem_counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }

    let filetime_to_secs = |ft: &FileTime| -> f64 {
        let ticks = (u64::from(ft.dw_high_date_time) << 32) | u64::from(ft.dw_low_date_time);
        ticks as f64 / 10_000_000.0
    };

    // SAFETY: `GetCurrentProcess` returns a valid pseudo-handle for the current process,
    // and all stack out-structs are properly initialized and size-tagged.
    unsafe {
        let proc_handle = GetCurrentProcess();
        let mut creation = FileTime {
            dw_low_date_time: 0,
            dw_high_date_time: 0,
        };
        let mut exit = FileTime {
            dw_low_date_time: 0,
            dw_high_date_time: 0,
        };
        let mut kernel = FileTime {
            dw_low_date_time: 0,
            dw_high_date_time: 0,
        };
        let mut user = FileTime {
            dw_low_date_time: 0,
            dw_high_date_time: 0,
        };
        let cpu_secs = if GetProcessTimes(
            proc_handle,
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        ) != 0
        {
            Some(filetime_to_secs(&kernel) + filetime_to_secs(&user))
        } else {
            None
        };

        let mut mem = std::mem::zeroed::<ProcessMemoryCounters>();
        mem.cb = std::mem::size_of::<ProcessMemoryCounters>() as u32;
        let (rss_mib, hwm_mib) =
            if GetProcessMemoryInfo(proc_handle, &mut mem, mem.cb) != 0 {
                (
                    Some(mem.working_set_size as f64 / (1024.0 * 1024.0)),
                    Some(mem.peak_working_set_size as f64 / (1024.0 * 1024.0)),
                )
            } else {
                (None, None)
            };
        (cpu_secs, rss_mib, hwm_mib)
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn read_process_cpu_and_rss() -> (Option<f64>, Option<f64>, Option<f64>) {
    (None, None, None)
}

pub(crate) struct ProcessResourceMonitor {
    stop: Arc<AtomicBool>,
    started_at: Instant,
    handle: Option<JoinHandle<ResourceSampleSummary>>,
}

impl ProcessResourceMonitor {
    pub(crate) fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let started_at = Instant::now();
        let handle = thread::Builder::new()
            .name("localdesk-res-mon".to_string())
            .spawn(move || {
                let pid = std::process::id();
                let mut acc = ResourceAccumulator::default();
                let (mut prev_cpu, rss0, hwm0) = read_process_cpu_and_rss();
                let mut prev_wall = Instant::now();
                let gpu0 = sample_local_gpu(pid);
                acc.push(None, rss0, hwm0, gpu0);

                while !stop_bg.load(Ordering::Acquire) {
                    let wait_start = Instant::now();
                    while !stop_bg.load(Ordering::Acquire)
                        && wait_start.elapsed() < Duration::from_millis(500)
                    {
                        thread::sleep(Duration::from_millis(40));
                    }
                    let (cur_cpu, rss, hwm) = read_process_cpu_and_rss();
                    let now = Instant::now();
                    let dt = now.duration_since(prev_wall).as_secs_f64();
                    let cpu_pct = match (prev_cpu, cur_cpu) {
                        (Some(c0), Some(c1)) if dt > 0.02 && c1 >= c0 => {
                            Some(((c1 - c0) / dt) * 100.0)
                        }
                        _ => None,
                    };
                    prev_cpu = cur_cpu;
                    prev_wall = now;
                    let gpu = sample_local_gpu(pid);
                    acc.push(cpu_pct, rss, hwm, gpu);
                }

                acc.finish(started_at.elapsed().as_secs_f64())
            })
            .ok();
        Self {
            stop,
            started_at,
            handle,
        }
    }

    pub(crate) fn finish(mut self) -> ResourceSampleSummary {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            if let Ok(summary) = h.join() {
                return summary;
            }
        }
        ResourceSampleSummary {
            elapsed_secs: self.started_at.elapsed().as_secs_f64(),
            ..Default::default()
        }
    }
}

impl Drop for ProcessResourceMonitor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn parse_kv_summary(stdout: &str) -> Option<ResourceSampleSummary> {
    let mut map = std::collections::HashMap::<&str, f64>::new();
    for line in stdout.lines() {
        let Some((k, v)) = line.trim().split_once('=') else {
            continue;
        };
        if let Ok(num) = v.trim().parse::<f64>() {
            if num.is_finite() && num >= 0.0 {
                map.insert(k.trim(), num);
            }
        }
    }
    if map.is_empty() {
        return None;
    }
    let elapsed_secs = map.get("ELAPSED_SECS").copied().unwrap_or(0.0);
    let cpu_avg_pct = map.get("CPU_AVG_PCT").copied();
    let rss_peak_mib = map.get("RSS_PEAK_MIB").copied();
    let rss_avg_mib = map.get("RSS_AVG_MIB").copied().or(rss_peak_mib);
    let gpu_util_peak_pct = map.get("GPU_UTIL_PEAK_PCT").copied();
    let gpu_enc_peak_pct = map.get("GPU_ENC_PEAK_PCT").copied();
    let gpu_dec_peak_pct = map.get("GPU_DEC_PEAK_PCT").copied();
    let vram_peak_mib = map.get("VRAM_PEAK_MIB").copied();
    let gpu_vram_total_used_peak_mib = map.get("GPU_VRAM_TOTAL_MIB").copied();
    Some(ResourceSampleSummary {
        sample_count: map.get("SAMPLES").map(|v| *v as usize).unwrap_or(2),
        elapsed_secs,
        cpu_avg_pct,
        cpu_peak_pct: map.get("CPU_PEAK_PCT").copied().or(cpu_avg_pct),
        rss_avg_mib,
        rss_peak_mib,
        gpu_util_avg_pct: gpu_util_peak_pct,
        gpu_util_peak_pct,
        gpu_enc_avg_pct: gpu_enc_peak_pct,
        gpu_enc_peak_pct,
        gpu_dec_avg_pct: gpu_dec_peak_pct,
        gpu_dec_peak_pct,
        vram_avg_mib: vram_peak_mib,
        vram_peak_mib,
        gpu_vram_total_used_peak_mib,
    })
}

/// Best-effort probes remote `localdesk` Host CPU%, RSS, and GPU/NVENC over SSH (`BatchMode=yes`).
/// Returns `None` gracefully if SSH or remote querying is unavailable.
pub(crate) fn sample_remote_host_resources_ssh(
    ssh_target: &str,
    duration: Duration,
) -> Option<ResourceSampleSummary> {
    let dur_secs = duration.as_secs().clamp(1, 30);
    let probe_script = format!(
        r#"if [ -x /mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe ]; then
  /mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe -NoProfile -Command '
    $p0 = Get-Process -Name localdesk -ErrorAction SilentlyContinue | Sort-Object WorkingSet64 -Descending | Select-Object -First 1
    if (-not $p0) {{ exit 0 }}
    $c0 = [double]$p0.CPU
    $t0 = Get-Date
    Start-Sleep -Seconds {dur_secs}
    $p1 = Get-Process -Id $p0.Id -ErrorAction SilentlyContinue
    if (-not $p1) {{ exit 0 }}
    $c1 = [double]$p1.CPU
    $dt = ((Get-Date) - $t0).TotalSeconds
    $cpuPct = if ($dt -gt 0.1 -and $c1 -ge $c0) {{ (($c1 - $c0) / $dt) * 100.0 }} else {{ 0.0 }}
    $rss0 = [double]$p0.WorkingSet64 / 1048576.0
    $rss1 = [double]$p1.WorkingSet64 / 1048576.0
    "SAMPLES=2"
    "ELAPSED_SECS=$([math]::Round($dt, 3))"
    "CPU_AVG_PCT=$([math]::Round($cpuPct, 2))"
    "RSS_AVG_MIB=$([math]::Round(($rss0 + $rss1) / 2.0, 2))"
    "RSS_PEAK_MIB=$([math]::Round([math]::Max($rss0, $rss1), 2))"
    if (Get-Command nvidia-smi.exe -ErrorAction SilentlyContinue) {{
      $g = (& nvidia-smi.exe --query-gpu=utilization.gpu,utilization.encoder,utilization.decoder,memory.used --format=csv,noheader,nounits 2>$null | Select-Object -First 1)
      if ($g) {{
        $parts = $g -split ","
        if ($parts.Count -ge 4) {{
          "GPU_UTIL_PEAK_PCT=$($parts[0].Trim())"
          "GPU_ENC_PEAK_PCT=$($parts[1].Trim())"
          "GPU_DEC_PEAK_PCT=$($parts[2].Trim())"
          "GPU_VRAM_TOTAL_MIB=$($parts[3].Trim())"
        }}
      }}
    }}
  '
else
  pid="$(pgrep -n -x localdesk || true)"
  [ -n "$pid" ] || exit 0
  clk="$(getconf CLK_TCK 2>/dev/null || echo 100)"
  read_cpu() {{ awk -F')' '{{print $NF}}' "/proc/$1/stat" 2>/dev/null | awk '{{print $12+$13}}'; }}
  read_rss() {{ awk '/^VmRSS:/ {{printf "%.2f", $2/1024.0}}' "/proc/$1/status" 2>/dev/null; }}
  c0="$(read_cpu "$pid")"; r0="$(read_rss "$pid")"; t0="$(date +%s%N)"
  sleep {dur_secs}
  c1="$(read_cpu "$pid")"; r1="$(read_rss "$pid")"; t1="$(date +%s%N)"
  [ -n "$c0" ] && [ -n "$c1" ] || exit 0
  awk -v c0="$c0" -v c1="$c1" -v r0="$r0" -v r1="$r1" -v t0="$t0" -v t1="$t1" -v clk="$clk" 'BEGIN {{
    dt = (t1 - t0) / 1e9;
    cpu = (dt > 0.1 && c1 >= c0) ? (((c1 - c0) / clk) / dt) * 100.0 : 0.0;
    printf "SAMPLES=2\nELAPSED_SECS=%.3f\nCPU_AVG_PCT=%.2f\nRSS_AVG_MIB=%.2f\nRSS_PEAK_MIB=%.2f\n", dt, cpu, (r0+r1)/2.0, (r0>r1?r0:r1);
  }}'
  if command -v nvidia-smi >/dev/null 2>&1; then
    g="$(nvidia-smi --query-gpu=utilization.gpu,utilization.encoder,utilization.decoder,memory.used --format=csv,noheader,nounits 2>/dev/null | head -n 1 || true)"
    if [ -n "$g" ]; then
      IFS=',' read -r gu ge gd gm <<EOF
$g
EOF
      echo "GPU_UTIL_PEAK_PCT=$(echo "$gu" | xargs)"
      echo "GPU_ENC_PEAK_PCT=$(echo "$ge" | xargs)"
      echo "GPU_DEC_PEAK_PCT=$(echo "$gd" | xargs)"
      echo "GPU_VRAM_TOTAL_MIB=$(echo "$gm" | xargs)"
    fi
  fi
fi"#
    );

    let out = Command::new("ssh")
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=5",
            ssh_target,
            &probe_script,
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_kv_summary(&String::from_utf8_lossy(&out.stdout))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_linux_proc_stat_even_with_spaces_and_parens_in_comm() {
        let line = "12345 (localdesk (render thread)) S 1 123 123 0 -1 4194304 100 0 0 0 450 120 0 0 20 0 4 0 999 0 0";
        assert_eq!(parse_proc_stat_ticks(line), Some(570));
        assert_eq!(parse_proc_stat_ticks("bad"), None);
    }

    #[test]
    fn parses_linux_proc_status_rss_and_hwm_kib_to_mib() {
        let status = "Name:\tlocaldesk\nVmPeak:\t  204800 kB\nVmHWM:\t  131072 kB\nVmRSS:\t   98304 kB\n";
        assert!((parse_proc_status_kib(status, "VmHWM:").unwrap() - 128.0).abs() < 1e-6);
        assert!((parse_proc_status_kib(status, "VmRSS:").unwrap() - 96.0).abs() < 1e-6);
        assert_eq!(parse_proc_status_kib(status, "Missing:"), None);
    }

    #[test]
    fn parses_nvidia_smi_csv_including_na_and_pid_vram() {
        let env = parse_nvidia_env_csv("NVIDIA GeForce RTX 2070, 595.112.07\n").unwrap();
        assert_eq!(env.name, "NVIDIA GeForce RTX 2070");
        assert_eq!(env.driver_version, "595.112.07");

        let gpu = parse_nvidia_gpu_sample_csv("18, 24, [N/A], 612\n").unwrap();
        assert_eq!(gpu.0, Some(18.0));
        assert_eq!(gpu.1, Some(24.0));
        assert_eq!(gpu.2, None);
        assert_eq!(gpu.3, Some(612.0));

        let apps = "952867, 388\n1074444, 160\n1074444, 210\n";
        assert_eq!(parse_nvidia_pid_vram_csv(apps, 1074444), Some(210.0));
        assert_eq!(parse_nvidia_pid_vram_csv(apps, 999999), None);
    }

    #[test]
    fn parses_remote_ssh_kv_summary_and_ignores_errors() {
        let raw = "SAMPLES=2\nELAPSED_SECS=5.012\nCPU_AVG_PCT=14.25\nRSS_AVG_MIB=120.5\nRSS_PEAK_MIB=128.0\nGPU_UTIL_PEAK_PCT=22\nGPU_ENC_PEAK_PCT=31\nGPU_DEC_PEAK_PCT=[N/A]\nGPU_VRAM_TOTAL_MIB=750\n";
        let rep = parse_kv_summary(raw).unwrap();
        assert_eq!(rep.sample_count, 2);
        assert!((rep.elapsed_secs - 5.012).abs() < 1e-6);
        assert_eq!(rep.cpu_avg_pct, Some(14.25));
        assert_eq!(rep.rss_peak_mib, Some(128.0));
        assert_eq!(rep.gpu_enc_peak_pct, Some(31.0));
        assert_eq!(rep.gpu_dec_peak_pct, None);
        assert_eq!(rep.gpu_vram_total_used_peak_mib, Some(750.0));
    }

    #[test]
    fn live_process_resource_monitor_reports_nonzero_rss() {
        let mon = ProcessResourceMonitor::start();
        std::thread::sleep(Duration::from_millis(60));
        let summary = mon.finish();
        assert!(summary.sample_count >= 1);
        assert!(summary.elapsed_secs >= 0.05);
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        assert!(summary.rss_peak_mib.unwrap_or(0.0) > 1.0);
    }
}
