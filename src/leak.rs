//! The leak rule, shared by the Windows monitor and the bench (bench.rs), so the bench scores
//! the exact code that raises alerts. Pure: no OS calls.

use std::collections::{HashMap, VecDeque};

use crate::loads;

pub const CAP: usize = 1440; // samples kept per series (24h at 60s)
pub const REALERT_SECS: f64 = 2.0 * 3600.0;
/// Samples in the spawn and trend windows (one an hour at 60 s).
const WINDOW: usize = 60;
/// A process this old is a long-lived owner (a shell, a build tool, an IDE), not a child.
pub const LONG_LIVED_SECS: f64 = 600.0;
const CHAIN_DEPTH: usize = 8;

/// What the owner walk needs of a process: parent pid, image name, age in seconds.
pub struct Anc { pub ppid: u32, pub name: String, pub age: f64 }

/// The owner a new process's spawn is charged to: the nearest ancestor that has lived
/// LONG_LIVED_SECS, so explorer > powershell > node charges node's churn to powershell when
/// it is old enough, else to explorer. If no ancestor is that old, the top of the walk owns it.
/// ponytail: a child whose parent already exited is not charged (no chain to walk); the
/// global spawn rate still counts it.
pub fn owner_of(ppid: u32, table: &HashMap<u32, Anc>) -> Option<(u32, &str)> {
    let (mut cur, mut top) = (ppid, None);
    for _ in 0..CHAIN_DEPTH {
        let Some(a) = table.get(&cur) else { break };
        top = Some((cur, a.name.as_str()));
        if a.age >= LONG_LIVED_SECS || a.ppid == cur || a.ppid == 0 { break; }
        cur = a.ppid;
    }
    top
}

/// The owner's key for its churn series: "sp:explorer.exe#900" (the pid keeps reused names apart).
pub fn spawn_key(name: &str, pid: u32) -> String { format!("sp:{}#{}", name, pid) }

/// The owner's image name from its churn series key ("sp:explorer.exe#900" -> "explorer.exe").
pub fn owner_name(key: &str) -> Option<&str> { key.strip_prefix("sp:").and_then(|x| x.rsplit_once('#')).map(|x| x.0) }

/// The child programs one owner started: one count map per cycle over the window. Several
/// children churning under one owner merge here into one card.
#[derive(Default)]
pub struct Kids { cycles: VecDeque<HashMap<String, u32>> }
impl Kids {
    pub fn push(&mut self, cycle: HashMap<String, u32>) {
        if self.cycles.len() >= WINDOW { self.cycles.pop_front(); }
        self.cycles.push_back(cycle);
    }
    /// True when nothing was started in the whole window.
    pub fn idle(&self) -> bool { self.cycles.iter().all(|c| c.is_empty()) }
    /// The three children with the most starts over the window, most first.
    pub fn top(&self) -> Vec<(String, u32)> {
        let mut sum: HashMap<&str, u32> = HashMap::new();
        for c in &self.cycles { for (k, v) in c { *sum.entry(k.as_str()).or_insert(0) += v; } }
        let mut v: Vec<(String, u32)> = sum.into_iter().map(|(k, n)| (k.to_string(), n)).collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        v.truncate(3);
        v
    }
}

/// The one card for an owner's churn: the combined rate, how steadily it held, its top children.
pub fn churn_card(owner: &str, rate: f64, share: f64, n: usize, children: &[(String, u32)]) -> String {
    let kids = if children.is_empty() { "none recorded".to_string() } else {
        children.iter().map(|(c, k)| format!("{} ({} started)", c, k)).collect::<Vec<_>>().join(", ")
    };
    format!("{} started child programs at {:.0} procs/min combined for an hour ({:.0}% of {} samples at 120 or more): processes are being started and ended in a loop. Top children: {}.",
        owner, rate, share * 100.0, n, kids)
}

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

/// Spawn churn: children that exit at once leave nothing to grow, so watch the rate itself, per
/// owner (spawn_key). A storm is the owner's rate held at `thr` or more for an hour; a build
/// bursts for minutes. Returns (mean rate, share of samples at or above thr, samples, current rate).
/// ponytail: an owner that really spawns 120+/min for a full hour is reported too (its card names
/// the owner and children, so the reader can tell); a build over ~54 min at that rate is one.
fn storm(s: &Series, thr: f64) -> Option<(f64, f64, usize, f64)> {
    let len = s.v.len();
    let pts: Vec<(f64, f64)> = s.v.iter().skip(len.saturating_sub(WINDOW)).cloned().collect();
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
    else if key.starts_with("sp:") { Some((120.0, "procs/min", "process spawn rate of one owner")) }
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
    if key.starts_with("sp:") {
        let hit = storm(s, thr);
        if hit.is_some() { s.last_alert = t; }
        return (learned, hit);
    }
    let Some(tr @ (slope, up, _, cur)) = s.trend(WINDOW) else { return (learned, None) };
    if slope < thr || up < 0.7 || !sustained(s, WINDOW, thr) { return (learned, None); }
    s.last_alert = t;
    // A size this program has loaded its models to before: not a leak.
    if prog.is_some_and(|p| loads.known(p, cur).is_some()) { return (learned, None); }
    (learned, Some(tr))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn anc(ppid: u32, name: &str, age: f64) -> Anc { Anc { ppid, name: name.into(), age } }

    #[test]
    fn owner_is_nearest_long_lived_ancestor() {
        // explorer (old) > powershell (young shell) > node (young child, parent of the churn)
        let t: HashMap<u32, Anc> = [(10, anc(1, "explorer.exe", 3.0 * 3600.0)), (20, anc(10, "powershell.exe", 30.0)), (30, anc(20, "node.exe", 5.0))].into_iter().collect();
        assert_eq!(owner_of(30, &t), Some((10, "explorer.exe")), "walks past the young shell to explorer");
        assert_eq!(owner_of(20, &t), Some((10, "explorer.exe")));
        // an old parent owns its own children (a build tool that runs for an hour)
        let t: HashMap<u32, Anc> = [(40, anc(10, "make.exe", 1200.0)), (10, anc(1, "explorer.exe", 3.0 * 3600.0))].into_iter().collect();
        assert_eq!(owner_of(40, &t), Some((40, "make.exe")));
        // no ancestor is old enough: the top of the walk owns it
        let t: HashMap<u32, Anc> = [(2, anc(1, "a.exe", 1.0)), (1, anc(0, "b.exe", 1.0))].into_iter().collect();
        assert_eq!(owner_of(2, &t), Some((1, "b.exe")));
        // parent already gone (not in the table): no owner
        assert_eq!(owner_of(99, &t), None);
        // a pid loop in the table ends at the depth cap instead of spinning
        let t: HashMap<u32, Anc> = [(5, anc(5, "loop.exe", 1.0))].into_iter().collect();
        assert_eq!(owner_of(5, &t), Some((5, "loop.exe")));
    }

    #[test]
    fn owner_key_round_trips_and_is_not_a_program_leak() {
        let k = spawn_key("explorer.exe", 900);
        assert_eq!(k, "sp:explorer.exe#900");
        assert_eq!(owner_name(&k), Some("explorer.exe"));
        assert_eq!(owner_name("pm:explorer.exe#900"), None);
        assert_eq!(program(&k), None);
    }

    #[test]
    fn children_of_one_owner_merge_into_top_three() {
        let mut k = Kids::default();
        k.push([("a".into(), 5), ("b".into(), 3)].into_iter().collect());
        k.push([("a".into(), 2), ("c".into(), 9), ("d".into(), 1)].into_iter().collect());
        k.push([("b".into(), 4)].into_iter().collect());
        // a 7, b 7 (ties by name), c 9, d 1 dropped
        assert_eq!(k.top(), vec![("c".to_string(), 9), ("a".to_string(), 7), ("b".to_string(), 7)]);
        assert!(!k.idle());
    }

    #[test]
    fn children_window_forgets_old_cycles() {
        let mut k = Kids::default();
        k.push([("old".into(), 100)].into_iter().collect());
        for _ in 0..WINDOW { k.push(HashMap::new()); }
        assert!(k.top().is_empty(), "the cycle that fell out of the window is gone");
        assert!(k.idle());
    }

    #[test]
    fn churn_card_names_owner_rate_and_children() {
        let c = churn_card("leaker.exe", 300.0, 1.0, 60, &[("cmd.exe".into(), 6000), ("hostname.exe".into(), 6000)]);
        assert!(c.starts_with("leaker.exe started child programs at 300 procs/min combined"), "{c}");
        assert!(c.contains("(100% of 60 samples"), "{c}");
        assert!(c.ends_with("Top children: cmd.exe (6000 started), hostname.exe (6000 started)."), "{c}");
        assert!(churn_card("x.exe", 150.0, 0.9, 60, &[]).ends_with("Top children: none recorded."));
    }
}
