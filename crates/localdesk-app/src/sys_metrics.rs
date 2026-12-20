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
    pub elapsed_secs: Option<f64>,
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
        let (gpu_util_avg_pct, gpu_util_peak_pct) = gpu_avg_peak(&self.gpu_util_samples);
        let (gpu_enc_avg_pct, gpu_enc_peak_pct) = gpu_avg_peak(&self.gpu_enc_samples);
        let (gpu_dec_avg_pct, gpu_dec_peak_pct) = gpu_avg_peak(&self.gpu_dec_samples);
        let (vram_avg_mib, vram_peak_mib) = gpu_avg_peak(&self.pid_vram_samples);
        let (_, gpu_vram_total_used_peak_mib) = avg_peak(&self.total_vram_samples);
        ResourceSampleSummary {
            sample_count: self.ticks,
            elapsed_secs: Some(elapsed_secs),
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

fn gpu_avg_peak(samples: &[f64]) -> (Option<f64>, Option<f64>) {
    let (avg, peak) = avg_peak(samples);
    (avg.filter(|_| samples.len() >= 2), peak)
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

#[cfg(target_os = "linux")]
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

type NvidiaGpuSample = (Option<f64>, Option<f64>, Option<f64>, Option<f64>);

fn parse_nvidia_gpu_sample_csv(stdout: &str) -> Option<NvidiaGpuSample> {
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
            elapsed_secs: Some(self.started_at.elapsed().as_secs_f64()),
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
    let fields: std::collections::HashMap<_, _> = stdout
        .lines()
        .filter_map(|line| line.trim().split_once('='))
        .map(|(k, v)| (k.trim(), v.trim()))
        .collect();
    let value = |key: &str| fields.get(key).and_then(|v| parse_nvidia_metric(v));
    let summary = ResourceSampleSummary {
        sample_count: fields
            .get("SAMPLES")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0),
        elapsed_secs: value("ELAPSED_SECS"),
        cpu_avg_pct: value("CPU_AVG_PCT"),
        cpu_peak_pct: value("CPU_PEAK_PCT"),
        rss_avg_mib: value("RSS_AVG_MIB"),
        rss_peak_mib: value("RSS_PEAK_MIB"),
        gpu_util_avg_pct: value("GPU_UTIL_AVG_PCT"),
        gpu_util_peak_pct: value("GPU_UTIL_PEAK_PCT"),
        gpu_enc_avg_pct: value("GPU_ENC_AVG_PCT"),
        gpu_enc_peak_pct: value("GPU_ENC_PEAK_PCT"),
        gpu_dec_avg_pct: value("GPU_DEC_AVG_PCT"),
        gpu_dec_peak_pct: value("GPU_DEC_PEAK_PCT"),
        vram_avg_mib: value("VRAM_AVG_MIB"),
        vram_peak_mib: value("VRAM_PEAK_MIB"),
        gpu_vram_total_used_peak_mib: value("GPU_VRAM_TOTAL_MIB"),
    };
    (summary != ResourceSampleSummary::default()).then_some(summary)
}

// Both remote shells feed this selector tab-separated PID + argv records.
// Parse the first subcommand only. Arguments, including tokens, stay on the remote machine.
const HOST_SELECTOR: &str = r#"
BEGIN { FS = "\t" }
{
    sub(/\r$/, "")
    exe = tolower($2)
    sub(/^.*[\\\/]/, "", exe)
    if ($1 !~ /^[0-9]+$/ || (exe != "localdesk" && exe != "localdesk.exe")) next
    for (i = 3; i <= NF; i++) {
        if ($i == "--log-dir" || $i == "--log-level") { i++; continue }
        if ($i ~ /^--log-(dir|level)=/) continue
        if ($i == "host") { count++; pid = $1 }
        break
    }
}
END { if (count == 1) print pid }
"#;

fn remote_probe_script(duration: Duration) -> String {
    let dur_secs = duration.as_secs().clamp(1, 30);
    format!(
        r#"export LC_ALL=C
ps=/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe
candidates() {{
  if [ -x "$ps" ]; then
    "$ps" -NoProfile -NonInteractive -Command '
      $ErrorActionPreference = "Stop"
      $rows = @(Get-CimInstance Win32_Process -Filter "Name = `"localdesk.exe`"")
      if ($rows | Where-Object {{ -not $_.CommandLine }}) {{ exit 1 }}
      foreach ($p in $rows) {{
        $tokens = [regex]::Matches($p.CommandLine, "(?:[^`"\s]+|`"[^`"]*`")+")
        $argv = foreach ($t in $tokens) {{ $t.Value.Replace("`"", "").Replace("`t"," ") }}
        "$($p.ProcessId)`t$($argv -join "`t")"
      }}'
  else
    for proc in /proc/[0-9]*; do
      IFS= read -r comm 2>/dev/null < "$proc/comm" || continue
      [ "$comm" = localdesk ] || continue
      args=$(tr "\t\n" "  " < "$proc/cmdline" | tr "\000" "\t")
      [ -n "$args" ] || return 1
      printf '%s\t%s\n' "${{proc##*/}}" "$args"
    done
  fi
}}
select_host() {{
  rows=$(candidates) || return 1
  printf '%s\n' "$rows" | awk '{HOST_SELECTOR}'
}}
pid=$(select_host) || exit 1
[ -n "$pid" ] || exit 1
if [ -x "$ps" ]; then
  "$ps" -NoProfile -NonInteractive -Command '
    $ErrorActionPreference = "Stop"
    [Threading.Thread]::CurrentThread.CurrentCulture = [Globalization.CultureInfo]::InvariantCulture
    $p0 = Get-Process -Id '"$pid"'
    $start = $p0.StartTime
    $c0 = $p0.CPU
    $rss0 = $p0.WorkingSet64 / 1048576.0
    $timer = [Diagnostics.Stopwatch]::StartNew()
    Start-Sleep -Seconds {dur_secs}
    $p1 = Get-Process -Id $p0.Id
    if ($p1.StartTime -ne $start) {{ exit 1 }}
    $c1 = $p1.CPU
    $dt = $timer.Elapsed.TotalSeconds
    $rss1 = $p1.WorkingSet64 / 1048576.0
    "SAMPLES=2"
    "ELAPSED_SECS=$dt"
    if ($null -ne $c0 -and $null -ne $c1 -and $dt -gt 0.1 -and $c1 -ge $c0) {{
      "CPU_AVG_PCT=$((($c1 - $c0) / $dt) * 100.0)"
    }}
    "RSS_AVG_MIB=$(($rss0 + $rss1) / 2.0)"
    "RSS_PEAK_MIB=$([math]::Max($rss0, $rss1))"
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
  ' || exit 1
else
  clk="$(getconf CLK_TCK)" || exit 1
  read_cpu() {{ awk -F')' '{{print $NF}}' "/proc/$pid/stat" | awk 'NF>=20 {{print $12+$13, $20}}'; }}
  read_rss() {{ awk '/^VmRSS:/ {{printf "%.2f", $2/1024.0}}' "/proc/$pid/status"; }}
  set -- $(read_cpu); [ "$#" = 2 ] || exit 1
  c0=$1; start=$2; r0=$(read_rss); t0=$(date +%s%N)
  sleep {dur_secs}
  set -- $(read_cpu); [ "$#" = 2 ] && [ "$start" = "$2" ] || exit 1
  c1=$1; r1=$(read_rss); t1=$(date +%s%N)
  awk -v c0="$c0" -v c1="$c1" -v r0="$r0" -v r1="$r1" -v t0="$t0" -v t1="$t1" -v clk="$clk" 'BEGIN {{
    dt = (t1 - t0) / 1e9;
    if (dt <= 0.1 || c1 < c0 || clk <= 0) exit 1;
    printf "SAMPLES=2\nELAPSED_SECS=%.3f\nCPU_AVG_PCT=%.2f\n", dt, ((c1-c0)/clk)/dt*100.0;
    if (r0 != "" && r1 != "") printf "RSS_AVG_MIB=%.2f\nRSS_PEAK_MIB=%.2f\n", (r0+r1)/2.0, (r0>r1?r0:r1);
  }}' || exit 1
  if command -v nvidia-smi >/dev/null 2>&1; then
    nvidia-smi --query-gpu=utilization.gpu,utilization.encoder,utilization.decoder,memory.used --format=csv,noheader,nounits 2>/dev/null |
      awk -F, 'NR==1 && NF>=4 {{print "GPU_UTIL_PEAK_PCT=" $1; print "GPU_ENC_PEAK_PCT=" $2; print "GPU_DEC_PEAK_PCT=" $3; print "GPU_VRAM_TOTAL_MIB=" $4}}'
  fi
fi
[ "$(select_host)" = "$pid" ]"#
    )
}

/// An ambiguous or changed Host has no attributable sample.
pub(crate) fn sample_remote_host_resources_ssh(
    ssh_target: &str,
    duration: Duration,
) -> Option<ResourceSampleSummary> {
    let probe_script = remote_probe_script(duration);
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
    fn remote_missing_metrics_stay_missing() {
        assert_eq!(gpu_avg_peak(&[25.0]), (None, Some(25.0)));
        assert_eq!(gpu_avg_peak(&[0.0, 30.0]), (Some(15.0), Some(30.0)));
        let s = parse_kv_summary("CPU_AVG_PCT=1\nRSS_PEAK_MIB=10\nGPU_UTIL_PEAK_PCT=7\nGPU_ENC_PEAK_PCT=4\nGPU_DEC_PEAK_PCT=3\nVRAM_PEAK_MIB=9").unwrap();
        assert_eq!(s.sample_count, 0);
        assert_eq!(s.elapsed_secs, None);
        assert_eq!(
            (s.cpu_peak_pct, s.rss_avg_mib, s.vram_avg_mib),
            (None, None, None)
        );
        assert_eq!(
            (s.gpu_util_avg_pct, s.gpu_enc_avg_pct, s.gpu_dec_avg_pct),
            (None, None, None)
        );
        let avg = parse_kv_summary(
            "SAMPLES=1.5\nCPU_PEAK_PCT=3\nRSS_AVG_MIB=0\nGPU_UTIL_AVG_PCT=0\nVRAM_AVG_MIB=4",
        )
        .unwrap();
        assert_eq!(avg.sample_count, 0);
        assert_eq!(avg.gpu_util_avg_pct, Some(0.0));
        assert_eq!(avg.rss_avg_mib, Some(0.0));
        assert_eq!(
            (
                avg.cpu_avg_pct,
                avg.rss_peak_mib,
                avg.gpu_util_peak_pct,
                avg.vram_peak_mib
            ),
            (None, None, None, None)
        );
        assert!(parse_kv_summary("UNKNOWN=99\nSAMPLES=garbage").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn remote_selector_requires_one_host_subcommand() {
        use std::io::Write;
        use std::process::Stdio;
        let select = |input: &str| {
            let mut child = Command::new("awk")
                .arg(HOST_SELECTOR)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(input.as_bytes())
                .unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success());
            String::from_utf8(out.stdout)
                .unwrap()
                .trim()
                .parse::<u32>()
                .ok()
        };
        let viewer = "30\tlocaldesk\tviewer\t--addr\thost\n";
        let host = "11\t/usr/bin/localdesk\t--log-dir\tmy logs\thost\t--unattended\n";
        let win = "22\tC:\\Program Files\\LocalDesk.exe\t--log-level=info\thost\r\n";
        assert_eq!(select(&format!("{viewer}{host}")), Some(11));
        assert_eq!(select(&format!("{win}{viewer}")), Some(22));
        assert_eq!(select(&format!("{host}{win}")), None);
        assert_eq!(select(viewer), None);
        assert_eq!(
            select("1\tlocaldesk\thosts\n2\tother\thost\n3\tlocaldesk\t--log-dir\thost\tviewer\n"),
            None
        );
        assert_eq!(select(""), None);
        let mut shell = Command::new("sh")
            .arg("-n")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        shell
            .stdin
            .take()
            .unwrap()
            .write_all(remote_probe_script(Duration::from_secs(1)).as_bytes())
            .unwrap();
        assert!(shell.wait().unwrap().success());
    }

    #[test]
    fn parses_remote_ssh_kv_summary_and_ignores_errors() {
        let raw = "SAMPLES=2\nELAPSED_SECS=5.012\nCPU_AVG_PCT=14.25\nRSS_AVG_MIB=120.5\nRSS_PEAK_MIB=128.0\nGPU_UTIL_PEAK_PCT=22\nGPU_ENC_PEAK_PCT=31\nGPU_DEC_PEAK_PCT=[N/A]\nGPU_VRAM_TOTAL_MIB=750\n";
        let rep = parse_kv_summary(raw).unwrap();
        assert_eq!(rep.sample_count, 2);
        assert!((rep.elapsed_secs.unwrap() - 5.012).abs() < 1e-6);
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
        assert!(summary.elapsed_secs.unwrap() >= 0.05);
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        assert!(summary.rss_peak_mib.unwrap_or(0.0) > 1.0);
    }
}
