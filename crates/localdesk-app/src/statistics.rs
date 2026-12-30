//! Descriptive statistics shared by telemetry and benchmark reports.
//! The caller decides whether nonfinite samples are meaningful.
pub(crate) fn sorted(values: &[f64]) -> Vec<f64> {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    sorted
}

pub(crate) fn sorted_median(sorted: &[f64]) -> Option<f64> {
    let n = sorted.len();
    let upper = *sorted.get(n / 2)?;
    Some(if n % 2 == 1 { upper } else { (sorted[n / 2 - 1] + upper) / 2.0 })
}

pub(crate) fn median(values: &[f64]) -> Option<f64> {
    sorted_median(&sorted(values))
}

// Analysis uses nearest rank. Viewer timing uses localdesk_core::percentile_f64.
pub(crate) fn percentile_nearest(values: &[f64], pct: f64) -> Option<f64> {
    let n = values.len();
    let rank = ((pct / 100.0) * n as f64).ceil() as usize;
    sorted(values).get(rank.clamp(1, n.max(1)) - 1).copied()
}
