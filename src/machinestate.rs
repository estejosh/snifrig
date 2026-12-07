//! The machine state file: what Ferryman reads to schedule heavy work. Free monitor, but written
//! only on a PC with a Ferryman folder (a fleet feature). snifrig only reports; it never starts or stops jobs.
//!
//! `<ferry root>/state/machine/<host>.json` (root from `ferry root show`; nothing is written when
//! there is none), written atomically (temp + rename), plus a copy `machine.json` in the data dir
//! for the fixer. Cadence: every 60 s; every 2 s while a heavy job runs (a snifrig queue `.run`
//! ticket, or a job in Ferryman's grants.jsonl). Fields:
//!   updated_at (epoch s), present, present_reason (input|fullscreen|call|away), idle_secs,
//!   cpu_pct, ram_free_mb, commit_pct, vram_free_mb (null if unknown), paging, paging_rate (hard
//!   page reads/s), slowdowns [{cause, since}], forecast [{start, expected_secs, confidence}] for the
//!   next 24 h, feel {input_lag_ms (scheduler delay of this thread), app_response_ms (how long the
//!   app in front takes to answer a do-nothing window message)}.
//!   protect (a call or meeting: no heavy work), activity {kind, app, since, cost {cpu_pct, ram_mb, gpu_pct,
//!   samples}}, full_stop (null or {since, until, free_gpu}), safe_reserve {cores, ram_mb, tested},
//!   recent_impact [{job, activity, bad, since}] (feel-meter moments while a heavy job ran, last 24 h).
//! presence.jsonl: one line a minute, {"t":epoch,"p":1|0,"k":activity,"cpu","ram","gpu","h":heavy job running}, size-capped. Forecast = weekly 7x24
//! profile of the last 4 weeks; until 7 days of history, a fixed 23:00-07:00 America/Guatemala window.

use crate::{fullstop, probe};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const FAST_SECS: f64 = 2.0;
pub const SLOW_SECS: f64 = 60.0;
const LOG: &str = "presence.jsonl";
const LOG_CAP: u64 = 3_000_000; // x2 with the .old copy: about 4 weeks of minutes with activity and cost per line
const IMPACT_LOG: &str = "job-impact.jsonl";
/// A feel-meter moment is slow when the scheduler is late by this much (ms) ...
pub const IMPACT_LAG_MS: f64 = 50.0;
/// ... or when the app in front takes this long to answer a do-nothing message (ms).
pub const IMPACT_RESP_MS: f64 = 300.0;
const WEEKS: f64 = 4.0;
const MIN_HISTORY_SECS: f64 = 7.0 * 86400.0;
const GT_OFFSET: i64 = -6 * 3600; // America/Guatemala: UTC-6, no daylight saving
const SLOW_KEEP_SECS: f64 = 3900.0; // slowdown.jsonl repeats a kind at most hourly

fn now() -> f64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0) }

/// Seconds between writes.
pub fn cadence(heavy: bool) -> f64 { if heavy { FAST_SECS } else { SLOW_SECS } }

/// A heavy job runs: a queue `.run` ticket, or a job in grants.jsonl (a line with a "name" or "pid").
pub fn heavy(dir: &Path) -> bool {
    if crate::queue::heavy_running(dir) { return true; }
    std::fs::read_to_string(dir.join("grants.jsonl")).map_or(false, |t| {
        t.lines().map(str::trim).filter(|l| l.starts_with('{')).any(|l| l.contains("\"name\":\"") && !l.contains("\"name\":\"\"") || l.contains("\"pid\":") && !l.contains("\"pid\":0"))
    })
}

/// Write `text` to `path` so a reader never sees half of it.
pub fn atomic_write(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(d) = path.parent() { std::fs::create_dir_all(d)?; }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path).map_err(|e| { let _ = std::fs::remove_file(&tmp); e })
}

fn append_capped(path: &Path, line: &str) {
    use std::io::Write;
    if std::fs::metadata(path).map_or(false, |m| m.len() > LOG_CAP) {
        let old = path.with_extension("old");
        let _ = std::fs::remove_file(&old);
        let _ = std::fs::rename(path, &old);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) { let _ = writeln!(f, "{}", line); }
}

// ---------- forecast ----------

#[derive(Clone, Debug, PartialEq)]
pub struct Window { pub start: f64, pub expected_secs: f64, pub confidence: f64 }

/// Weekly 7x24 slot (Sunday 00h = 0) of a unix time, on Guatemala's clock.
fn slot(t: f64) -> usize {
    let l = t as i64 + GT_OFFSET;
    (((l.div_euclid(86400) + 4).rem_euclid(7)) * 24 + l.rem_euclid(86400) / 3600) as usize
}

/// 23:00-07:00 Guatemala, the part within the next 24 h.
pub fn fallback(now: f64) -> Vec<Window> {
    let d0 = ((now as i64 + GT_OFFSET).div_euclid(86400)) * 86400 - GT_OFFSET; // local midnight, as unix
    (-1..=1i64).filter_map(|d| {
        let (s, e) = ((d0 + d * 86400 + 23 * 3600) as f64, (d0 + d * 86400 + 31 * 3600) as f64);
        (e > now && s < now + 86400.0).then(|| Window { start: s.max(now), expected_secs: e - s.max(now), confidence: 0.5 })
    }).collect()
}

/// Parse presence.jsonl text into (unix minute, present), sorted.
fn parse_log(text: &str) -> Vec<(i64, bool)> {
    let mut v: Vec<(i64, bool)> = text.lines().filter_map(|l| {
        let t = l.split("\"t\":").nth(1)?.split(|c: char| !c.is_ascii_digit()).next()?.parse::<i64>().ok()?;
        let p = l.split("\"p\":").nth(1)?.trim_start().starts_with('1');
        Some((t.div_euclid(60), p))
    }).collect();
    v.sort();
    v.dedup_by_key(|x| x.0);
    v
}

/// Windows of likely absence in the next 24 h, from the log: the weekly profile of the last 4 weeks
/// (probability away, and the typical away run from that hour). Fewer than 7 days of log: the fixed window.
pub fn forecast(now: f64, log: &str) -> Vec<Window> {
    let all = parse_log(log);
    let Some(first) = all.first() else { return fallback(now) };
    if now - first.0 as f64 * 60.0 < MIN_HISTORY_SECS { return fallback(now); }
    let cut = ((now - WEEKS * 7.0 * 86400.0) / 60.0) as i64;
    let v: Vec<&(i64, bool)> = all.iter().filter(|x| x.0 >= cut).collect();
    let (mut away, mut tot) = ([0f64; 168], [0f64; 168]);
    for &&(m, p) in &v { let s = slot(m as f64 * 60.0); tot[s] += 1.0; if !p { away[s] += 1.0; } }
    // Away runs (a gap over 2 minutes means the monitor was off: the run ends). For each hour a run
    // touches, the minutes it lasts from the later of the hour's start and the run's start.
    let (mut run_sum, mut run_n) = ([0f64; 168], [0f64; 168]);
    let mut i = 0;
    while i < v.len() {
        if v[i].1 { i += 1; continue; }
        let mut j = i;
        while j + 1 < v.len() && !v[j + 1].1 && v[j + 1].0 - v[j].0 <= 2 { j += 1; }
        let (a, b) = (v[i].0, v[j].0);
        let mut h = a.div_euclid(60);
        while h * 60 <= b { let s = slot(h as f64 * 3600.0); run_sum[s] += (b - (h * 60).max(a) + 1) as f64; run_n[s] += 1.0; h += 1; }
        i = j + 1;
    }
    let h0 = (now / 3600.0).floor() * 3600.0;
    let mut out: Vec<Window> = Vec::new();
    let mut cur: Option<(f64, usize, f64, f64)> = None; // (start, hours, sum p, typical run secs at first hour)
    for k in 0..=24 {
        let t = h0 + k as f64 * 3600.0;
        let s = slot(t);
        let p = if tot[s] > 0.0 { away[s] / tot[s] } else { 0.0 };
        if p >= 0.5 {
            match cur.as_mut() { Some(c) => { c.1 += 1; c.2 += p; } None => cur = Some((t, 1, p, if run_n[s] > 0.0 { run_sum[s] / run_n[s] * 60.0 } else { 0.0 })) }
        } else if let Some(c) = cur.take() { out.push(finish(c, now)); }
    }
    if let Some(c) = cur { out.push(finish(c, now)); }
    out
}

fn finish(c: (f64, usize, f64, f64), now: f64) -> Window {
    let start = c.0.max(now);
    let span = c.0 + c.1 as f64 * 3600.0 - start;
    Window { start, expected_secs: if c.3 > 0.0 { c.3.min(span.max(60.0)).max(60.0) } else { span }, confidence: c.2 / c.1 as f64 }
}

// ---------- slowdowns, paging, vram ----------

/// Slowdown kinds still in effect, (cause, since): the newest record of each kind within the last
/// hour, started `minutes` before it was written. Plus the paging rate if "paging" is one of them.
pub fn slowdowns(text: &str, now: f64) -> (Vec<(String, f64)>, f64) {
    let mut by: Vec<(String, f64, f64)> = Vec::new(); // kind, unix, since
    for l in text.lines() {
        let (Some(k), Some(u)) = (crate::json_str(l, "kind"), field(l, "unix")) else { continue };
        if now - u > SLOW_KEEP_SECS { continue; }
        let since = u - field(l, "minutes").unwrap_or(0.0) * 60.0;
        match by.iter_mut().find(|x| x.0 == k) { Some(x) if x.1 < u => *x = (k, u, since), None => by.push((k, u, since)), _ => {} }
    }
    let rate = text.lines().filter(|l| crate::json_str(l, "kind").as_deref() == Some("paging")).filter(|l| field(l, "unix").map_or(false, |u| now - u <= SLOW_KEEP_SECS))
        .last().and_then(|l| field(l, "value")).unwrap_or(0.0);
    (by.into_iter().map(|x| (x.0, x.2)).collect(), rate)
}

pub fn field(l: &str, k: &str) -> Option<f64> {
    let pat = format!("\"{}\":", k);
    let r = &l[l.find(&pat)? + pat.len()..];
    r.split(|c: char| !(c.is_ascii_digit() || matches!(c, '.' | '-'))).next()?.parse().ok()
}

/// Free video memory in MB from gpu.json (written every 5 min by the gpu probe), None when stale.
pub fn vram_free(text: &str, now: f64) -> Option<f64> {
    let (u, t, used) = (field(text, "unix")?, field(text, "total_mb")?, field(text, "used_mb")?);
    (now - u < 900.0 && t > 0.0).then(|| (t - used).max(0.0))
}

/// VRAM in use, % of the card, from gpu.json; None when stale.
pub fn vram_used_pct(text: &str, now: f64) -> Option<f64> {
    let (u, t, used) = (field(text, "unix")?, field(text, "total_mb")?, field(text, "used_mb")?);
    (now - u < 900.0 && t > 0.0).then(|| (used / t * 100.0).clamp(0.0, 100.0))
}

// ---------- activity ----------

/// Apps that make a call or a meeting when the mic or the camera is open.
pub const MEETING_APPS: &[&str] = &["zoom.exe", "teams.exe", "ms-teams.exe", "discord.exe", "slack.exe", "skype.exe", "webexmta.exe", "webex.exe", "whereby.exe"];
const VIDEO_APPS: &[&str] = &["vlc.exe", "mpc-hc64.exe", "mpc-hc.exe", "mpc-be64.exe", "mpv.exe", "wmplayer.exe", "potplayer64.exe", "plex.exe"];
const CREATIVE_APPS: &[&str] = &["photoshop.exe", "blender.exe", "resolve.exe", "adobe premiere pro.exe", "afterfx.exe", "illustrator.exe", "krita.exe", "gimp-2.10.exe", "clipstudiopaint.exe"];
const BUILD_APPS: &[&str] = &["code.exe", "devenv.exe", "rustrover64.exe", "idea64.exe", "windowsterminal.exe", "pwsh.exe", "powershell.exe", "cmd.exe", "bash.exe"];

#[derive(Clone, Debug, PartialEq)]
pub struct Activity { pub kind: &'static str, pub app: String }

/// What Josh is doing, from facts the caller gathered. A mic or camera open is a call, or a meeting
/// when a meeting app runs. Full screen is a game, or a video when the app in front is a player.
/// Then idle; then creative or build by the app in front; else browsing. Pure.
pub fn classify(av_open: bool, meeting: Option<&str>, fullscreen: bool, idle: f64, fg_exe: &str) -> Activity {
    if av_open {
        return match meeting {
            Some(m) => Activity { kind: "meeting", app: m.to_string() },
            None => Activity { kind: "call", app: fg_exe.to_string() },
        };
    }
    let kind = if fullscreen { if VIDEO_APPS.contains(&fg_exe) { "video" } else { "game" } }
        else if idle >= probe::AWAY_SECS { "idle" }
        else if CREATIVE_APPS.contains(&fg_exe) { "creative" }
        else if BUILD_APPS.contains(&fg_exe) { "build" }
        else { "browsing" };
    Activity { kind, app: fg_exe.to_string() }
}

/// A call or a meeting: no heavy work at all, whatever the input idle.
pub fn protects(kind: &str) -> bool { kind == "call" || kind == "meeting" }

/// The meeting app running, or a browser tab that is a meeting (Google Meet in the window title).
fn meeting_app(procs: &[(u32, u32, String)], title: &str) -> Option<String> {
    if let Some(p) = procs.iter().find(|p| MEETING_APPS.contains(&p.2.as_str())) { return Some(p.2.clone()); }
    (title.contains("Google Meet") || title.contains("Meet -")).then(|| "meet (browser)".to_string())
}

/// The activity now. `av_open`: the mic or the camera is in use.
pub fn activity(av_open: bool, idle: f64, fullscreen: bool) -> Activity {
    let (fg, title) = fullstop::foreground();
    let meeting = if av_open { meeting_app(&fullstop::processes(), &title) } else { None };
    classify(av_open, meeting.as_deref(), fullscreen, idle, &fg)
}

/// The activity now, gathered the way the monitor gathers it (for `can-i-start`).
pub fn gather(idle: f64, fullscreen: bool) -> Activity {
    activity(probe::mic_in_use() || probe::camera_in_use(), idle, fullscreen)
}

/// Per activity: average (CPU %, RAM used MB, VRAM used %, minutes) over the last 4 weeks. Only minutes
/// when Ferryman ran no heavy job, so its own load is not charged to what Josh was doing.
pub fn costs(log: &str, now: f64) -> BTreeMap<String, (f64, f64, f64, u64)> {
    let mut m: BTreeMap<String, (f64, f64, f64, u64)> = BTreeMap::new();
    for l in log.lines() {
        let (Some(k), Some(t)) = (crate::json_str(l, "k"), field(l, "t")) else { continue };
        if now - t > WEEKS * 7.0 * 86400.0 || field(l, "h") != Some(0.0) { continue; }
        let e = m.entry(k).or_insert((0.0, 0.0, 0.0, 0));
        e.0 += field(l, "cpu").unwrap_or(0.0);
        e.1 += field(l, "ram").unwrap_or(0.0);
        e.2 += field(l, "gpu").unwrap_or(0.0);
        e.3 += 1;
    }
    for e in m.values_mut() { let n = e.3 as f64; e.0 /= n; e.1 /= n; e.2 /= n; }
    m
}

/// Feel-meter moments while a heavy job ran, last 24 h: (job, activity, count, first time), most first,
/// at most 5. Ferryman reads this so it stops repeating a job that hurt Josh.
pub fn impact_top(log: &str, now: f64) -> Vec<(String, String, u32, f64)> {
    let mut m: BTreeMap<(String, String), (u32, f64)> = BTreeMap::new();
    for l in log.lines() {
        let (Some(job), Some(act), Some(t)) = (crate::json_str(l, "job"), crate::json_str(l, "activity"), field(l, "t")) else { continue };
        if now - t > 86400.0 { continue; }
        let e = m.entry((job, act)).or_insert((0, t));
        e.0 += 1;
        if t < e.1 { e.1 = t; }
    }
    let mut v: Vec<(String, String, u32, f64)> = m.into_iter().map(|((j, a), (n, s))| (j, a, n, s)).collect();
    v.sort_by(|a, b| b.2.cmp(&a.2));
    v.truncate(5);
    v
}

/// The away reserve: (cores, RAM MB, tested). The one a passed reserve test set (`reserve.json`), else
/// the full reserve: a quarter of the cores and 16 GB.
pub fn safe_reserve(dir: &Path, cores: usize) -> (u32, f64, bool) {
    if let Ok(t) = std::fs::read_to_string(dir.join("reserve.json")) {
        if t.contains("\"pass\":true") {
            if let (Some(c), Some(r)) = (field(&t, "cores"), field(&t, "ram_mb")) { return (c as u32, r, true); }
        }
    }
    (((cores as f64) * 0.25).ceil().max(1.0) as u32, 16384.0, false)
}

/// The first heavy job's name: its grants.jsonl "name", else a live `.run` ticket's name. "" if none.
fn heavy_job(dir: &Path) -> String {
    let grant = std::fs::read_to_string(dir.join("grants.jsonl")).unwrap_or_default().lines().find_map(|l| crate::json_str(l, "name").filter(|n| !n.is_empty()));
    if let Some(n) = grant { return n; }
    std::fs::read_dir(dir.join("queue")).ok().into_iter().flatten().flatten().find_map(|e| {
        let p = e.path();
        if p.extension()?.to_str()? != "run" { return None; }
        std::fs::read_to_string(p).ok()?.split('\t').nth(1).map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
    }).unwrap_or_default()
}

/// Presence log, both halves (the rotated copy first).
fn presence_log(dir: &Path) -> String {
    format!("{}{}", std::fs::read_to_string(dir.join(LOG).with_extension("old")).unwrap_or_default(), std::fs::read_to_string(dir.join(LOG)).unwrap_or_default())
}

// ---------- the file ----------

pub struct Snap {
    pub t: f64, pub present: bool, pub reason: &'static str, pub idle: f64, pub cpu: f64, pub ram_free: f64, pub commit: f64,
    pub vram_free: Option<f64>, pub paging: bool, pub paging_rate: f64, pub slow: Vec<(String, f64)>, pub forecast: Vec<Window>,
    pub input_lag: f64, pub app_resp: f64,
    pub activity: Activity, pub activity_since: f64, pub cost: (f64, f64, f64, u64), pub full_stop: Option<fullstop::Stop>,
    pub safe: (u32, f64, bool), pub impact: Vec<(String, String, u32, f64)>,
}

fn esc(s: &str) -> String { s.replace('\\', "\\\\").replace('"', "\\\"") }

pub fn render(s: &Snap) -> String {
    let slow = s.slow.iter().map(|(c, t)| format!("{{\"cause\":\"{}\",\"since\":{:.0}}}", esc(c), t)).collect::<Vec<_>>().join(",");
    let fc = s.forecast.iter().map(|w| format!("{{\"start\":{:.0},\"expected_secs\":{:.0},\"confidence\":{:.2}}}", w.start, w.expected_secs, w.confidence)).collect::<Vec<_>>().join(",");
    let act = format!("{{\"kind\":\"{}\",\"app\":\"{}\",\"since\":{:.0},\"cost\":{{\"cpu_pct\":{:.1},\"ram_mb\":{:.0},\"gpu_pct\":{:.1},\"samples\":{}}}}}",
        s.activity.kind, esc(&s.activity.app), s.activity_since, s.cost.0, s.cost.1, s.cost.2, s.cost.3);
    let full = s.full_stop.as_ref().filter(|x| x.active(s.t)).map_or("null".to_string(), |x| format!("{{\"since\":{:.0},\"until\":{:.0},\"free_gpu\":{}}}", x.since, x.until, x.free_gpu));
    let imp = s.impact.iter().map(|(j, a, n, t)| format!("{{\"job\":\"{}\",\"activity\":\"{}\",\"bad\":{},\"since\":{:.0}}}", esc(j), esc(a), n, t)).collect::<Vec<_>>().join(",");
    let safe = format!("{{\"cores\":{},\"ram_mb\":{:.0},\"tested\":{}}}", s.safe.0, s.safe.1, s.safe.2);
    format!("{{\"updated_at\":{:.0},\"present\":{},\"present_reason\":\"{}\",\"idle_secs\":{:.1},\"cpu_pct\":{:.1},\"ram_free_mb\":{:.0},\"commit_pct\":{:.1},\"vram_free_mb\":{},\"paging\":{},\"paging_rate\":{:.0},\"slowdowns\":[{}],\"forecast\":[{}],\"feel\":{{\"input_lag_ms\":{:.0},\"app_response_ms\":{:.0}}},\"protect\":{},\"activity\":{},\"full_stop\":{},\"safe_reserve\":{},\"recent_impact\":[{}]}}",
        s.t, s.present, s.reason, s.idle, s.cpu, s.ram_free, s.commit,
        s.vram_free.map_or("null".to_string(), |v| format!("{:.0}", v)), s.paging, s.paging_rate, slow, fc, s.input_lag, s.app_resp,
        protects(s.activity.kind), act, full, safe, imp)
}

// ---------- the machine ----------

/// (free RAM MB, total RAM MB) now.
pub fn ram_mb() -> (f64, f64) { let (_, free, total) = sys::memory(); (free, total) }

#[cfg(windows)]
mod sys {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::ProcessStatus::{GetPerformanceInfo, PERFORMANCE_INFORMATION};
    use windows_sys::Win32::System::Threading::GetSystemTimes;
    #[derive(Default)]
    pub struct Cpu(Option<(u64, u64)>);
    fn ft(f: FILETIME) -> u64 { (f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64 }
    impl Cpu {
        /// Busy % since the last call (0 on the first).
        pub fn pct(&mut self) -> f64 {
            let z = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
            let (mut i, mut k, mut u) = (z, z, z);
            if unsafe { GetSystemTimes(&mut i, &mut k, &mut u) } == 0 { return 0.0; }
            let (idle, total) = (ft(i), ft(k) + ft(u)); // kernel time includes idle
            let r = self.0.map_or(0.0, |(pi, pt)| { let dt = total.saturating_sub(pt) as f64; if dt > 0.0 { (1.0 - idle.saturating_sub(pi) as f64 / dt) * 100.0 } else { 0.0 } });
            self.0 = Some((idle, total));
            r.clamp(0.0, 100.0)
        }
    }
    /// (commit %, free RAM MB, total RAM MB).
    pub fn memory() -> (f64, f64, f64) {
        let mut pi: PERFORMANCE_INFORMATION = unsafe { std::mem::zeroed() };
        pi.cb = std::mem::size_of::<PERFORMANCE_INFORMATION>() as u32;
        if unsafe { GetPerformanceInfo(&mut pi, pi.cb) } == 0 || pi.CommitLimit == 0 { return (0.0, 0.0, 0.0) }
        let mb = pi.PageSize as f64 / 1048576.0;
        (pi.CommitTotal as f64 / pi.CommitLimit as f64 * 100.0, pi.PhysicalAvailable as f64 * mb, pi.PhysicalTotal as f64 * mb)
    }
    pub fn host() -> String { std::env::var("COMPUTERNAME").unwrap_or_default().to_lowercase() }
    /// `ferry root show`, first line; no window.
    pub fn ferry_root_output() -> Option<String> {
        use std::os::windows::process::CommandExt;
        let o = std::process::Command::new("ferry").args(["root", "show"]).stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null())
            .creation_flags(0x0800_0000).output().ok()?;
        Some(String::from_utf8_lossy(&o.stdout).into_owned())
    }
}

#[cfg(not(windows))]
mod sys {
    #[derive(Default)]
    pub struct Cpu(Option<(u64, u64)>);
    impl Cpu {
        pub fn pct(&mut self) -> f64 {
            let s = std::fs::read_to_string("/proc/stat").unwrap_or_default();
            let n: Vec<u64> = s.lines().next().unwrap_or("").split_whitespace().skip(1).filter_map(|x| x.parse().ok()).collect();
            if n.len() < 5 { return 0.0; }
            let (idle, total) = (n[3] + n[4], n.iter().sum::<u64>());
            let r = self.0.map_or(0.0, |(pi, pt)| { let dt = total.saturating_sub(pt) as f64; if dt > 0.0 { (1.0 - idle.saturating_sub(pi) as f64 / dt) * 100.0 } else { 0.0 } });
            self.0 = Some((idle, total));
            r.clamp(0.0, 100.0)
        }
    }
    pub fn memory() -> (f64, f64, f64) {
        let mi = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
        let kb = |k: &str| mi.lines().find(|l| l.starts_with(k)).and_then(|l| l.split_whitespace().nth(1)).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
        let lim = kb("CommitLimit:");
        (if lim > 0.0 { kb("Committed_AS:") / lim * 100.0 } else { 0.0 }, kb("MemAvailable:") / 1024.0, kb("MemTotal:") / 1024.0)
    }
    pub fn host() -> String {
        std::env::var("HOSTNAME").ok().filter(|h| !h.is_empty()).or_else(|| std::fs::read_to_string("/etc/hostname").ok()).unwrap_or_default().trim().to_lowercase()
    }
    pub fn ferry_root_output() -> Option<String> {
        let o = std::process::Command::new("ferry").args(["root", "show"]).stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null()).output().ok()?;
        Some(String::from_utf8_lossy(&o.stdout).into_owned())
    }
}

/// `<ferry root>/state/machine`, or the data dir when ferry is not here.
fn state_dir(data: &Path) -> PathBuf {
    sys::ferry_root_output().and_then(|o| o.lines().next().map(|l| PathBuf::from(l.trim())))
        .filter(|p| p.is_dir()).map_or_else(|| data.to_path_buf(), |p| p.join("state").join("machine"))
}

/// Start the writer thread (the long-running monitor only).
pub fn start(dir: PathBuf) {
    let _ = std::thread::Builder::new().name("machine-state".into()).stack_size(512 * 1024).spawn(move || run(&dir));
}

fn run(dir: &Path) {
    let host = { let h = sys::host(); if h.is_empty() { "machine".to_string() } else { h } };
    let mut out_dir = state_dir(dir);
    let mut cpu = sys::Cpu::default();
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    let (mut fc, mut fc_at, mut last_min) = (Vec::new(), 0.0f64, 0i64);
    let (mut lag, mut resolved) = (0.0f64, 0.0f64);
    // Learned every 10 min from the logs: per-activity cost, recent feel-meter impact, the away reserve.
    let (mut learned, mut impact, mut safe) = (BTreeMap::new(), Vec::new(), safe_reserve(dir, cores));
    let (mut act_kind, mut act_since, mut last_impact) = ("", 0.0f64, 0.0f64);
    loop {
        let t = now();
        let (idle, fs) = (probe::idle_secs(), probe::fullscreen_d3d());
        let call = probe::mic_in_use() || probe::camera_in_use();
        let (present, reason) = probe::presence(idle, fs, call);
        let act = activity(call, idle, fs);
        if act.kind != act_kind { act_kind = act.kind; act_since = t; }
        let heavy_now = heavy(dir);
        if t - fc_at >= 600.0 {
            let log = presence_log(dir);
            fc = forecast(t, &log);
            learned = costs(&log, t);
            impact = impact_top(&std::fs::read_to_string(dir.join(IMPACT_LOG)).unwrap_or_default(), t);
            safe = safe_reserve(dir, cores);
            fc_at = t;
        }
        let (sl, rate) = slowdowns(&std::fs::read_to_string(dir.join("slowdown.jsonl")).unwrap_or_default(), t);
        let (commit, ram_free, ram_total) = sys::memory();
        let gpu = std::fs::read_to_string(dir.join("gpu.json")).unwrap_or_default();
        let (cpu_now, gpu_pct, resp) = (cpu.pct(), vram_used_pct(&gpu, t).unwrap_or(0.0), probe::app_ping_ms());
        let ram_used = (ram_total - ram_free).max(0.0);
        let cost = learned.get(act.kind).copied().unwrap_or((0.0, 0.0, 0.0, 0));
        let snap = Snap { t, present, reason, idle, cpu: cpu_now, ram_free, commit, vram_free: vram_free(&gpu, t),
            paging: sl.iter().any(|s| s.0 == "paging"), paging_rate: rate, slow: sl, forecast: fc.clone(), input_lag: lag, app_resp: resp,
            activity: act.clone(), activity_since: act_since, cost, full_stop: fullstop::read(dir), safe, impact: impact.clone() };
        let text = render(&snap);
        // A fleet feature: written only when this PC has a Ferryman folder. Without one nothing is
        // written, so the fixer's peak mode (which reads machine.json) stays off for everyone else.
        if out_dir != dir {
            if atomic_write(&out_dir.join(format!("{}.json", host)), &text).is_err() { out_dir = state_dir(dir); }
            let _ = atomic_write(&dir.join("machine.json"), &text);
        } else {
            let _ = std::fs::remove_file(dir.join("machine.json"));
        }
        // After the first write: `ferry root show` can take seconds. Looked up again every 10 min until found.
        if out_dir == dir && t - resolved >= 600.0 { out_dir = state_dir(dir); resolved = t; }
        let m = (t / 60.0) as i64;
        if m != last_min {
            last_min = m;
            // One line a minute: presence, what Josh was doing and what it cost (h = 1 while Ferryman ran heavy work).
            append_capped(&dir.join(LOG), &format!("{{\"t\":{:.0},\"p\":{},\"k\":\"{}\",\"cpu\":{:.1},\"ram\":{:.0},\"gpu\":{:.1},\"h\":{}}}",
                t, present as u8, act.kind, cpu_now, ram_used, gpu_pct, heavy_now as u8));
        }
        // The feel meter: a slow moment while a heavy job runs, with the job and what Josh was doing. At most one a minute.
        if heavy_now && (lag > IMPACT_LAG_MS || resp > IMPACT_RESP_MS) && t - last_impact >= 60.0 {
            last_impact = t;
            let job = heavy_job(dir);
            append_capped(&dir.join(IMPACT_LOG), &format!("{{\"t\":{:.0},\"job\":\"{}\",\"activity\":\"{}\",\"lag\":{:.0},\"resp\":{:.0}}}",
                t, esc(if job.is_empty() { "job" } else { &job }), act.kind, lag, resp));
        }
        // Sleep in 1 s steps so a heavy job starting shortens the wait; the overshoot is the input lag reading.
        let t0 = Instant::now();
        let mut over = 0.0f64;
        while t0.elapsed().as_secs_f64() < cadence(heavy(dir)) {
            let s = Instant::now();
            std::thread::sleep(Duration::from_millis(500));
            over = over.max(s.elapsed().as_secs_f64() * 1000.0 - 500.0);
            // Away flips to present within ~2 s of input, whatever the cadence (one cheap idle read per step).
            if !present && probe::idle_secs() < 2.0 { break; }
        }
        lag = over.max(0.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("snifrig-ms-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }
    // Wed 2026-12-02 00:00 UTC; Guatemala is 18:00 Tue.
    const T0: f64 = 1_796_169_600.0;

    #[test]
    fn presence_rules() {
        use probe::presence as p;
        assert_eq!(p(0.5, false, false), (true, "input"));
        assert_eq!(p(599.0, false, false), (true, "input"));
        assert_eq!(p(600.0, false, false), (false, "away"));
        assert_eq!(p(3600.0, true, false), (true, "fullscreen"));
        assert_eq!(p(3600.0, false, true), (true, "call"));
        // an idle game running in the background is not full screen and not a call: away
        assert_eq!(p(7200.0, false, false), (false, "away"));
    }

    #[test]
    fn cadence_follows_heavy_jobs() {
        let d = tmp("cad");
        assert!(!heavy(&d) && cadence(heavy(&d)) == 60.0);
        std::fs::write(d.join("grants.jsonl"), "{\"reserve_cpu_pct\":5,\"reserve_mem_mb\":4096}\n").unwrap();
        assert!(!heavy(&d), "a reserve line is not a job");
        std::fs::write(d.join("grants.jsonl"), "{\"reserve_cpu_pct\":5}\n{\"name\":\"cargo.exe\",\"cpu_pct\":30}\n").unwrap();
        assert!(heavy(&d) && cadence(true) == 2.0);
        std::fs::remove_file(d.join("grants.jsonl")).unwrap();
        std::fs::create_dir_all(d.join("queue")).unwrap();
        std::fs::write(d.join("queue").join("1.run"), format!("{}\tjob\t0", std::process::id())).unwrap();
        assert!(heavy(&d), "a live .run ticket is a heavy job");
        std::fs::write(d.join("queue").join("1.run"), "999999999\tjob\t0").unwrap();
        assert!(!heavy(&d), "a dead one is not");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn atomic_write_replaces_and_leaves_no_temp() {
        let d = tmp("atomic");
        let f = d.join("sub").join("host.json");
        atomic_write(&f, "{\"a\":1}").unwrap();
        atomic_write(&f, "{\"a\":2}").unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "{\"a\":2}");
        assert_eq!(std::fs::read_dir(d.join("sub")).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn forecast_without_history_is_the_fixed_night() {
        // 18:00 Guatemala: tonight 23:00 -> 07:00 (8 h), starting in 5 h.
        let w = forecast(T0, "");
        assert_eq!(w.len(), 1);
        assert_eq!((w[0].start, w[0].expected_secs), (T0 + 5.0 * 3600.0, 8.0 * 3600.0));
        // 02:00 Guatemala: inside the window, 5 h left.
        let w = forecast(T0 + 8.0 * 3600.0, "");
        assert_eq!((w[0].start, w[0].expected_secs), (T0 + 8.0 * 3600.0, 5.0 * 3600.0));
        // Under 7 days of log still falls back.
        let log: String = (0..3 * 1440).map(|m| format!("{{\"t\":{},\"p\":1}}\n", T0 - 3.0 * 86400.0 + m as f64 * 60.0)).collect();
        assert_eq!(forecast(T0, &log), fallback(T0));
    }

    #[test]
    fn forecast_learns_from_four_weeks() {
        // 28 days, away every day 01:00-05:00 Guatemala, present otherwise.
        let start = T0 - 28.0 * 86400.0;
        let log: String = (0..28 * 1440).map(|m| {
            let t = start + m as f64 * 60.0;
            let hr = ((t as i64 + GT_OFFSET).rem_euclid(86400)) / 3600;
            format!("{{\"t\":{:.0},\"p\":{}}}\n", t, if (1..5).contains(&hr) { 0 } else { 1 })
        }).collect();
        let w = forecast(T0, &log);
        assert_eq!(w.len(), 1, "{:?}", w);
        assert_eq!(w[0].start, T0 + 7.0 * 3600.0); // 01:00 Guatemala, 7 h from 18:00
        assert!((w[0].expected_secs - 4.0 * 3600.0).abs() < 120.0, "{:?}", w);
        assert!(w[0].confidence > 0.95);
    }

    #[test]
    fn slowdowns_and_vram_read_the_monitor_files() {
        let now = 10_000.0;
        let text = format!("{{\"unix\":{},\"kind\":\"paging\",\"value\":3800.0,\"minutes\":38.0}}\n{{\"unix\":{},\"kind\":\"thermal\",\"value\":1,\"minutes\":1.0}}\n", now - 60.0, now - 5000.0);
        let (s, rate) = slowdowns(&text, now);
        assert_eq!(s, vec![("paging".to_string(), now - 60.0 - 38.0 * 60.0)]);
        assert_eq!(rate, 3800.0);
        assert_eq!(vram_free("{\"unix\":9990,\"used_mb\":16000,\"total_mb\":24576}", now), Some(8576.0));
        assert_eq!(vram_free("{\"unix\":1,\"used_mb\":1,\"total_mb\":2}", now), None);
    }

    fn snap(t: f64) -> Snap {
        Snap { t, present: false, reason: "away", idle: 700.0, cpu: 3.0, ram_free: 1000.0, commit: 40.0, vram_free: None, paging: false, paging_rate: 0.0,
            slow: vec![("paging".into(), 1.0)], forecast: vec![Window { start: 9.0, expected_secs: 3600.0, confidence: 0.8 }], input_lag: 2.0, app_resp: 3.0,
            activity: Activity { kind: "call", app: "teams.exe".into() }, activity_since: 1.0, cost: (12.5, 4096.0, 30.0, 7), full_stop: None,
            safe: (1, 4096.0, true), impact: vec![("cargo".into(), "call".into(), 3, 2.0)] }
    }

    #[test]
    fn render_has_the_agreed_fields() {
        let j = render(&snap(5.0));
        for k in ["updated_at", "present", "present_reason", "idle_secs", "cpu_pct", "ram_free_mb", "commit_pct", "vram_free_mb\":null", "paging", "slowdowns", "forecast", "input_lag_ms", "app_response_ms", "expected_secs", "confidence", "cause", "since",
            "protect\":true", "activity", "kind", "app", "cost", "cpu_pct", "ram_mb", "gpu_pct", "samples", "full_stop\":null", "safe_reserve", "tested\":true", "recent_impact", "bad"] {
            assert!(j.contains(&format!("\"{}", k.trim_start_matches('"'))) || j.contains(k), "missing {} in {}", k, j);
        }
        assert!(j.contains("\"full_stop\":null") && j.contains("\"bad\":3"), "{}", j);
    }

    #[test]
    fn the_detectors_classify_what_josh_is_doing() {
        assert_eq!(classify(true, Some("zoom.exe"), false, 0.0, "zoom.exe").kind, "meeting", "a meeting app with the mic or camera open");
        assert_eq!(classify(true, None, true, 0.0, "game.exe").kind, "call", "a call beats full screen");
        assert_eq!(classify(false, None, true, 0.0, "game.exe").kind, "game");
        assert_eq!(classify(false, None, true, 0.0, "vlc.exe").kind, "video", "full screen in a player is a video");
        assert_eq!(classify(false, None, false, 900.0, "code.exe").kind, "idle", "no input for 10 min, whatever is in front");
        assert_eq!(classify(false, None, false, 0.0, "photoshop.exe").kind, "creative");
        assert_eq!(classify(false, None, false, 0.0, "code.exe").kind, "build");
        assert_eq!(classify(false, None, false, 0.0, "chrome.exe").kind, "browsing");
        assert!(protects("call") && protects("meeting") && !protects("game") && !protects("idle"));
        // a meeting protects, a browsing minute does not
        assert!(protects(classify(true, None, false, 0.0, "x.exe").kind));
        let procs = [(5u32, 1u32, "explorer.exe".to_string()), (9, 1, "zoom.exe".to_string())];
        assert_eq!(meeting_app(&procs, ""), Some("zoom.exe".to_string()));
        assert_eq!(meeting_app(&procs[..1], "Meet - standup - Google Chrome"), Some("meet (browser)".to_string()));
        assert_eq!(meeting_app(&procs[..1], "Notes"), None);
    }

    #[test]
    fn cost_is_learned_from_the_minutes_ferryman_was_not_running() {
        let now = 1_000_000.0;
        let log = format!(
            "{{\"t\":{:.0},\"p\":1,\"k\":\"call\",\"cpu\":10.0,\"ram\":4000,\"gpu\":20.0,\"h\":0}}
             {{\"t\":{:.0},\"p\":1,\"k\":\"call\",\"cpu\":30.0,\"ram\":6000,\"gpu\":40.0,\"h\":0}}
             {{\"t\":{:.0},\"p\":1,\"k\":\"call\",\"cpu\":99.0,\"ram\":9000,\"gpu\":99.0,\"h\":1}}
             {{\"t\":{:.0},\"p\":0,\"k\":\"idle\",\"cpu\":1.0,\"ram\":2000,\"gpu\":0.0,\"h\":0}}
",
            now - 60.0, now - 120.0, now - 180.0, now - 240.0);
        let c = costs(&log, now);
        assert_eq!(c["call"], (20.0, 5000.0, 30.0, 2), "heavy minute left out");
        assert_eq!(c["idle"], (1.0, 2000.0, 0.0, 1));
        assert!(costs(&log, now + 5.0 * 7.0 * 86400.0).is_empty(), "older than 4 weeks: not learned");
    }

    #[test]
    fn impact_counts_slow_moments_per_job_and_activity_for_a_day() {
        let now = 500_000.0;
        let mut log = String::new();
        for i in 0..4 { log += &format!("{{\"t\":{:.0},\"job\":\"cargo\",\"activity\":\"call\",\"lag\":80,\"resp\":10}}
", now - 100.0 * i as f64); }
        log += &format!("{{\"t\":{:.0},\"job\":\"ffmpeg\",\"activity\":\"game\",\"lag\":0,\"resp\":900}}
", now - 10.0);
        log += &format!("{{\"t\":{:.0},\"job\":\"old\",\"activity\":\"game\",\"lag\":0,\"resp\":900}}
", now - 2.0 * 86400.0);
        let top = impact_top(&log, now);
        assert_eq!(top.len(), 2, "the 2-day-old moment is out");
        assert_eq!((top[0].0.as_str(), top[0].1.as_str(), top[0].2), ("cargo", "call", 4));
        assert_eq!(top[0].3, now - 300.0, "first moment in the window");
    }

    #[test]
    fn the_away_reserve_is_the_full_one_until_a_test_passes() {
        let d = tmp("reserve");
        assert_eq!(safe_reserve(&d, 16), (4, 16384.0, false), "a quarter of 16 cores, 16 GB");
        assert_eq!(safe_reserve(&d, 2).0, 1, "at least one core");
        std::fs::write(d.join("reserve.json"), "{\"pass\":false,\"cores\":1,\"ram_mb\":4096}").unwrap();
        assert_eq!(safe_reserve(&d, 16), (4, 16384.0, false), "a failed test keeps the full reserve");
        std::fs::write(d.join("reserve.json"), "{\"pass\":true,\"cores\":1,\"ram_mb\":4096}").unwrap();
        assert_eq!(safe_reserve(&d, 16), (1, 4096.0, true));
        let _ = std::fs::remove_dir_all(&d);
    }
}
