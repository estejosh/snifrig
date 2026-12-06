//! The leak rule, shared by the Windows monitor and the bench (bench.rs), so the bench scores
//! the exact code that raises alerts. Pure: no OS calls.

use std::collections::VecDeque;

use crate::loads;

pub const CAP: usize = 1440; // samples kept per series (24h at 60s)
pub const REALERT_SECS: f64 = 2.0 * 3600.0;

pub struct Series { pub v: VecDeque<(f64, f64)>, pub last_seen: u64, pub last_alert: f64, pub learned: bool }
impl Series {
    pub fn new() -> Self { Series { v: VecDeque::new(), last_seen: 0, last_alert: 0.0, learned: false } }
    pub fn push(&mut self, t: f64, x: f64, cycle: u64) {
        if self.v.len() >= CAP { self.v.pop_front(); }
        self.v.push_back((t, x));
        self.last_seen = cycle;
    }
    /// (slope per hour, share of non-decreasing steps, points used, current value) over the last n points
    pub fn trend(&self, n: usize) -> Option<(f64, f64, usize, f64)> {
        let len = self.v.len();
        let m = len.min(n);
        if m < 10 { return None; }
        let pts: Vec<(f64, f64)> = self.v.iter().skip(len - m).cloned().collect();
        let t0 = pts[0].0;
        if pts[m - 1].0 - t0 < 300.0 { return None; } // need at least 5 minutes of history, or short bursts look like leaks
        let slope = slope(&pts)?;
        let up = pts.windows(2).filter(|w| w[1].1 >= w[0].1).count() as f64 / (m - 1) as f64;
        Some((slope, up, m, pts[m - 1].1))
    }
}

/// Least-squares slope per hour of (time s, value) points.
fn slope(pts: &[(f64, f64)]) -> Option<f64> {
    let t0 = pts.first()?.0;
    let (mut sx, mut sy, mut sxx, mut sxy) = (0.0, 0.0, 0.0, 0.0);
    for &(t, y) in pts { let x = (t - t0) / 3600.0; sx += x; sy += y; sxx += x * x; sxy += x * y; }
    let k = pts.len() as f64;
    let den = k * sxx - sx * sx;
    if den.abs() < 1e-12 { return None; }
    Some((k * sxy - sx * sy) / den)
}

/// A leak alert needs this much history: a one-off climb (WSL filling its page cache, a build,
/// a short-lived compiler) is over well inside it.
pub const MIN_SPAN_SECS: f64 = 1800.0;

/// Sustained growth, not a climb that levels off: split the trend window into thirds; every
/// third must grow at `thr` or more, and the last at least half as fast as the first.
fn sustained(s: &Series, n: usize, thr: f64) -> bool {
    let pts: Vec<(f64, f64)> = s.v.iter().skip(s.v.len().saturating_sub(n)).cloned().collect();
    if pts.len() < 15 || pts[pts.len() - 1].0 - pts[0].0 < MIN_SPAN_SECS { return false; }
    let r: Vec<f64> = pts.chunks(pts.len().div_ceil(3)).filter_map(slope).collect();
    r.len() == 3 && r.iter().all(|&x| x >= thr) && r[2] >= 0.5 * r[0]
}

/// Spawn churn: children that exit at once leave nothing to grow, so watch the rate itself.
/// A storm is the rate held at `thr` or more for an hour; a build bursts for minutes.
/// Returns (mean rate, share of samples at or above thr, samples, current rate).
/// ponytail: a build that really spawns 120+/min for a full hour is reported too; group by
/// parent chain (roadmap M2) to tell it apart.
fn storm(s: &Series, thr: f64) -> Option<(f64, f64, usize, f64)> {
    let len = s.v.len();
    let pts: Vec<(f64, f64)> = s.v.iter().skip(len.saturating_sub(60)).cloned().collect();
    if pts.len() < 30 || pts[pts.len() - 1].0 - pts[0].0 < 3300.0 { return None; }
    let k = pts.len() as f64;
    let share = pts.iter().filter(|p| p.1 >= thr).count() as f64 / k;
    (share >= 0.9).then(|| (pts.iter().map(|p| p.1).sum::<f64>() / k, share, pts.len(), pts[pts.len() - 1].1))
}

/// Which series are watched for leaks: (threshold per hour, unit, what it is).
pub fn rule(key: &str) -> Option<(f64, &'static str, &'static str)> {
    if key.starts_with("tag:") { Some((25.0, "MB/h", "kernel pool tag")) }
    else if key.starts_with("ph:") { Some((1500.0, "handles/h", "process handles")) }
    else if key.starts_with("pm:") { Some((200.0, "MB/h", "process private memory")) }
    else if key == "g:paged" || key == "g:nonpaged" { Some((100.0, "MB/h", "kernel pool")) }
    else if key == "g:commit" { Some((1024.0, "MB/h", "committed memory")) }
    else if key == "g:Proc_per_min" { Some((120.0, "procs/min", "process spawn rate")) }
    else { None }
}

/// The program name of a per-process memory series ("pm:python.exe#12" -> "python.exe").
pub fn program(key: &str) -> Option<&str> { key.strip_prefix("pm:").and_then(|x| x.rsplit_once('#')).map(|x| x.0) }

/// One cycle of the leak rule for one series at time t. Returns (a model load was learned this
/// cycle, the trend if this is a leak to report now). Marks the series alerted, so it stays
/// quiet for REALERT_SECS.
pub fn judge(key: &str, s: &mut Series, loads: &mut loads::Loads, t: f64) -> (bool, Option<(f64, f64, usize, f64)>) {
    let Some((thr, _, _)) = rule(key) else { return (false, None) };
    let prog = program(key);
    let mut learned = false;
    if let Some(p) = prog {
        let rose = matches!((s.v.front(), s.v.back()), (Some(a), Some(b)) if b.1 - a.1 >= 1024.0);
        if !s.learned && rose {
            if let Some(mb) = loads::settled(&s.v.iter().cloned().collect::<Vec<_>>()) {
                s.learned = true;
                loads.learn(p, mb);
                learned = true;
            }
        }
    }
    if t - s.last_alert < REALERT_SECS { return (learned, None); }
    if key == "g:Proc_per_min" {
        let hit = storm(s, thr);
        if hit.is_some() { s.last_alert = t; }
        return (learned, hit);
    }
    let Some(tr @ (slope, up, _, cur)) = s.trend(60) else { return (learned, None) };
    if slope < thr || up < 0.7 || !sustained(s, 60, thr) { return (learned, None); }
    s.last_alert = t;
    // A size this program has loaded its models to before: not a leak.
    if prog.is_some_and(|p| loads.known(p, cur).is_some()) { return (learned, None); }
    (learned, Some(tr))
}
