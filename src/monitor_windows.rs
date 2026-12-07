//! snifrig - low-footprint Windows leak monitor (library: monitor loop, report, license steps, install).
//! One process, no child processes, no GPU use, idle priority, hard self-budgets.
//! Reads kernel tables directly (NtQuerySystemInformation) instead of spawning tools.
use std::collections::{HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives};
use windows_sys::Win32::System::ProcessStatus::{GetPerformanceInfo, PERFORMANCE_INFORMATION};
use windows_sys::Win32::System::Threading::{CreateMutexW, GetCurrentProcess, SetPriorityClass, IDLE_PRIORITY_CLASS};

#[link(name = "ntdll", kind = "raw-dylib")]
extern "system" {
    fn NtQuerySystemInformation(class: u32, buf: *mut u8, len: u32, ret: *mut u32) -> i32;
}

const MAX_BUF: usize = 64 << 20;
const JSONL_CAP: u64 = 1 << 20;
const ALERT_CAP: u64 = 256 << 10;
const MB: f64 = 1048576.0;

pub mod notice;
pub mod verdict;
mod gpu_throttle;
mod dupes;
mod cpuhog;
mod wslwatch;
use crate::loads;
use crate::leak::{self, Series, REALERT_SECS};
use crate::pooltag;
#[cfg(test)]
use crate::leak::CAP;
mod slowdown;
mod report;
#[path = "../fixer/src/os_ext.rs"]
#[allow(dead_code)]
pub mod os_ext;
#[path = "../fixer/src/junk.rs"]
#[allow(dead_code)]
pub mod junk;
#[path = "../fixer/src/disk.rs"]
#[allow(dead_code)]
pub mod disk;
#[path = "../fixer/src/drivers.rs"]
#[allow(dead_code)]
pub mod drivers;
const SLOW_CAP: u64 = 512 << 10;

// ---------- raw readers ----------
fn u16_at(b: &[u8], o: usize) -> u16 { u16::from_le_bytes([b[o], b[o + 1]]) }
fn u32_at(b: &[u8], o: usize) -> u32 { u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) }
fn u64_at(b: &[u8], o: usize) -> u64 { u64::from_le_bytes(b[o..o + 8].try_into().unwrap()) }

fn query(class: u32, buf: &mut Vec<u8>) -> bool {
    loop {
        let mut ret: u32 = 0;
        let st = unsafe { NtQuerySystemInformation(class, buf.as_mut_ptr(), buf.len() as u32, &mut ret) };
        if st == 0 { return true; }
        let u = st as u32;
        if u == 0xC000_0004 || u == 0xC000_0023 {
            let need = (ret as usize + 65536).max(buf.len() * 2);
            if need > MAX_BUF { return false; }
            buf.resize(need, 0);
            continue;
        }
        return false;
    }
}

#[derive(Clone)]
struct Proc { pid: u32, ppid: u32, name: String, handles: u32, ws: u64, private: u64, created: u64, threads: u32, cpu: u64 }

fn read_procs(buf: &mut Vec<u8>) -> Option<Vec<Proc>> {
    if !query(5, buf) { return None; }
    let base = buf.as_ptr() as u64;
    let mut out = Vec::with_capacity(700);
    let mut off = 0usize;
    loop {
        if off + 208 > buf.len() { break; }
        let next = u32_at(buf, off) as usize;
        let nlen = u16_at(buf, off + 56) as usize;
        let nptr = u64_at(buf, off + 64);
        let pid = u64_at(buf, off + 80) as u32;
        let name = if nlen > 0 && nptr >= base && ((nptr - base) as usize) + nlen <= buf.len() {
            let no = (nptr - base) as usize;
            let w: Vec<u16> = (0..nlen / 2).map(|i| u16::from_le_bytes([buf[no + 2 * i], buf[no + 2 * i + 1]])).collect();
            String::from_utf16_lossy(&w)
        } else if pid == 0 { "Idle".into() } else { String::new() };
        out.push(Proc {
            pid, ppid: u64_at(buf, off + 88) as u32, name,
            handles: u32_at(buf, off + 96), ws: u64_at(buf, off + 144), private: u64_at(buf, off + 200),
            created: u64_at(buf, off + 32), threads: u32_at(buf, off + 4),
            cpu: u64_at(buf, off + 40).wrapping_add(u64_at(buf, off + 48)),
        });
        if next == 0 { break; }
        off += next;
    }
    Some(out)
}

struct Tag { name: String, bytes: u64, live: i64, allocs: u64 }

fn read_tags(buf: &mut Vec<u8>) -> Option<Vec<Tag>> {
    if !query(22, buf) { return None; }
    let n = u32_at(buf, 0) as usize;
    let mut out = Vec::with_capacity(n.min(8192));
    for i in 0..n {
        let e = 8 + i * 40;
        if e + 40 > buf.len() { break; }
        let name: String = buf[e..e + 4].iter().map(|&c| if (32..127).contains(&c) { c as char } else { '?' }).collect();
        let pu = u64_at(buf, e + 16);
        let nu = u64_at(buf, e + 32);
        let live = (u32_at(buf, e + 4) as i64 - u32_at(buf, e + 8) as i64) + (u32_at(buf, e + 24) as i64 - u32_at(buf, e + 28) as i64);
        let bytes = pu + nu;
        let allocs = u32_at(buf, e + 4) as u64 + u32_at(buf, e + 24) as u64;
        if bytes > 0 { out.push(Tag { name, bytes, live, allocs }); }
    }
    Some(out)
}

struct Glob { commit_mb: f64, limit_mb: f64, avail_mb: f64, total_mb: f64, paged_mb: f64, nonpaged_mb: f64, handles: f64, procs: f64, threads: f64 }

fn read_glob() -> Glob {
    let mut pi: PERFORMANCE_INFORMATION = unsafe { std::mem::zeroed() };
    pi.cb = std::mem::size_of::<PERFORMANCE_INFORMATION>() as u32;
    unsafe { GetPerformanceInfo(&mut pi, pi.cb) };
    let ps = pi.PageSize as f64;
    Glob {
        commit_mb: pi.CommitTotal as f64 * ps / MB, limit_mb: pi.CommitLimit as f64 * ps / MB,
        avail_mb: pi.PhysicalAvailable as f64 * ps / MB, total_mb: pi.PhysicalTotal as f64 * ps / MB,
        paged_mb: pi.KernelPaged as f64 * ps / MB, nonpaged_mb: pi.KernelNonpaged as f64 * ps / MB,
        handles: pi.HandleCount as f64, procs: pi.ProcessCount as f64, threads: pi.ThreadCount as f64,
    }
}

fn disks() -> Vec<(String, f64, f64)> {
    let mut v = Vec::new();
    let mask = unsafe { GetLogicalDrives() };
    for i in 0..26u32 {
        if mask >> i & 1 == 0 { continue; }
        let root: Vec<u16> = format!("{}:\\", (b'A' + i as u8) as char).encode_utf16().chain(Some(0)).collect();
        if unsafe { GetDriveTypeW(root.as_ptr()) } != 3 { continue; }
        let (mut free, mut tot, mut tf) = (0u64, 0u64, 0u64);
        if unsafe { GetDiskFreeSpaceExW(root.as_ptr(), &mut free, &mut tot, &mut tf) } != 0 {
            v.push((format!("{}:", (b'A' + i as u8) as char), free as f64 / MB / 1024.0, tot as f64 / MB / 1024.0));
        }
    }
    v
}

fn tag_hint(tag: &str) -> &'static str {
    match tag {
        "Toke" | "SeAt" | "SeTd" | "SeTl" => "token objects: security tokens are being kept alive. Usually process-spawn churn (short-lived child processes, esp. Git-bash/msys scripts in loops) or a service/driver holding token references. Cut spawn rate, find the top spawner below, then restart the offender; a reboot clears what is already leaked.",
        "FMfn" | "FMfc" | "FMsl" | "FMfl" => "Filter Manager name/context cache: a file-system minifilter (antivirus, backup, sync, container) is holding per-file contexts. Check `fltmc filters` (admin) and update/exclude paths in the AV or sync tool.",
        "WCsc" | "WCri" | "WCsn" => "wcifs.sys (Windows Container Isolation): stream contexts not freed. Seen after a burst of file access through container/MSIX/bind layers; clears on reboot. Check Windows updates for wcifs fixes.",
        "File" | "Filo" => "file objects held open at kernel level (often a driver or the System process). Compare System-process handle count; if it grows, a driver is leaking handles - update/remove recently added file-system drivers.",
        "NtfF" | "NtfC" | "NtfR" | "NtFs" => "NTFS metadata caches: often benign and reclaimable after large directory scans. Only act if commit is also climbing.",
        "Proc" | "Thre" | "Job " => "process/thread/job objects retained after exit: some process is holding handles to dead processes. Look at processes with very high handle counts and restart them.",
        "MmSt" | "Mm  " | "MmCa" => "memory-manager structures (mapped sections): large mapped-file use or many open section views. Check for apps mapping big files.",
        _ => "unknown tag: correlate growth with spawn rate / a specific app.",
    }
}

// ---------- helpers ----------
fn now() -> f64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0) }
fn esc(s: &str) -> String { s.replace('\\', "\\\\").replace('"', "\\\"") }

fn iso(t: f64) -> String {
    let s = t as i64;
    let (days, rem) = (s.div_euclid(86400), s.rem_euclid(86400));
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", y, m, d, rem / 3600, rem % 3600 / 60, rem % 60)
}

/// Append a line; when the file passes `cap` bytes it is rotated to `.old` (so disk use is bounded at 2x cap).
fn append_capped(path: &PathBuf, line: &str, cap: u64) {
    if let Ok(m) = fs::metadata(path) {
        if m.len() > cap {
            let old = path.with_extension("old");
            let _ = fs::remove_file(&old);
            let _ = fs::rename(path, &old);
        }
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{}", line);
    }
}

fn mb(x: u64) -> f64 { x as f64 / MB }

fn top_n<T, F: Fn(&T) -> f64>(v: &mut Vec<T>, n: usize, key: F) {
    v.sort_by(|a, b| key(b).partial_cmp(&key(a)).unwrap_or(std::cmp::Ordering::Equal));
    v.truncate(n);
}

// ---------- monitor ----------
/// The monitor never checks less often than this, even when it backs off (self_guard).
const MAX_INTERVAL: f64 = 600.0;

/// An issue with no repeat for this long counts as resolved; seen again after that, it is shown again.
const ISSUE_OPEN_SECS: f64 = 6.0 * 3600.0;

/// "pm:python.exe#123" and "pm:python.exe#456" are one issue: the alert key without its pid.
fn issue_key(key: &str) -> String {
    match key.rsplit_once('#') { Some((k, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => k.to_string(), _ => key.to_string() }
}

/// issues.txt: "key<TAB>first<TAB>last<TAB>count" per line, so a restart does not show them again.
fn load_issues(dir: &PathBuf) -> HashMap<String, (f64, f64, u32)> {
    fs::read_to_string(dir.join("issues.txt")).unwrap_or_default().lines().filter_map(|l| {
        let f: Vec<&str> = l.split('\t').collect();
        (f.len() == 4).then(|| Some((f[0].to_string(), (f[1].parse().ok()?, f[2].parse().ok()?, f[3].parse().ok()?)))).flatten()
    }).collect()
}

fn save_issues(dir: &PathBuf, m: &HashMap<String, (f64, f64, u32)>, t: f64) {
    let s: String = m.iter().filter(|(_, v)| t - v.1 < 7.0 * 86400.0).map(|(k, v)| format!("{}\t{:.0}\t{:.0}\t{}\n", k, v.0, v.1, v.2)).collect();
    let tmp = dir.join("issues.txt.tmp");
    if fs::write(&tmp, s).is_ok() { let _ = fs::rename(&tmp, dir.join("issues.txt")); }
}

struct Mon {
    dir: PathBuf,
    interval: f64,
    /// The interval asked for at start; backing off returns here once the PC calms down.
    base_interval: f64,
    /// Open issues (alert key without pid): first seen, last seen, times seen.
    issues: HashMap<String, (f64, f64, u32)>,
    buf: Vec<u8>,
    cycle: u64,
    series: HashMap<String, Series>,
    cool: HashMap<String, f64>,
    prev_alloc: HashMap<String, u64>,
    tag_live: HashMap<String, i64>,
    young: Vec<(String, u32)>,
    /// Spawn churn per owner (sp: series): the owner's pid, and the children it started per cycle.
    churn: HashMap<String, (u32, leak::Kids)>,
    /// (pid, created) of processes already counted as starts, so each is counted once.
    counted: HashSet<(u32, u64)>,
    top_tags: Vec<(String, f64)>,
    own_cpu: VecDeque<f64>,
    last_own: Option<(f64, u64)>,
    base: Option<(u64, u32)>,
    base_threads: u32,
    quiet: bool,
    last_alert_t: f64,
    last_alert_msg: String,
    alert_times: VecDeque<f64>,
    spawner: String,
    last_burst: f64,
    rebase: bool,
    slow: slowdown::Slow,
    dup_det: dupes::Dupes,
    recent_slow: VecDeque<(f64, String)>,
    pub dupes: Vec<String>,
    verdict: Option<verdict::Verdict>,
    cpu_prev: HashMap<u32, u64>,
    cpu_t: f64,
    cpuhog: cpuhog::CpuHogs,
    wsl: wslwatch::WslWatch,
    /// Sizes AI apps load their models to, learned, so a load is not called a leak.
    loads: loads::Loads,
    busy_streak: u32,
    total_cpu_pct: Option<f64>,
    t0: Instant,
}

impl Mon {
    fn new(dir: PathBuf, interval: f64, quiet: bool) -> Self {
        let mut m = Mon::new_inner(dir.clone(), interval, quiet);
        m.slow.dir = Some(dir);
        m
    }

    fn new_inner(dir: PathBuf, interval: f64, quiet: bool) -> Self {
        Mon {
            issues: load_issues(&dir), loads: loads::Loads::open(&dir), dir, interval, base_interval: interval, buf: vec![0u8; 1 << 20], cycle: 0, series: HashMap::new(), cool: HashMap::new(),
            prev_alloc: HashMap::new(), tag_live: HashMap::new(), young: Vec::new(), churn: HashMap::new(), counted: HashSet::new(), top_tags: Vec::new(),
            own_cpu: VecDeque::new(), last_own: None, base: None, base_threads: 0, quiet,
            last_alert_t: 0.0, last_alert_msg: String::new(), alert_times: VecDeque::new(), spawner: String::new(), last_burst: -1e9, rebase: false,
            slow: slowdown::Slow::open(), recent_slow: VecDeque::new(), dupes: Vec::new(), dup_det: dupes::Dupes::new(), verdict: None, cpu_prev: HashMap::new(), cpu_t: 0.0, cpuhog: cpuhog::CpuHogs::new(), wsl: wslwatch::WslWatch::new(), busy_streak: 0, total_cpu_pct: None, t0: Instant::now(),
        }
    }

    fn put(&mut self, key: String, t: f64, x: f64) {
        let c = self.cycle;
        self.series.entry(key).or_insert_with(Series::new).push(t, x, c);
    }

    fn alert(&mut self, t: f64, key: &str, msg: &str) {
        // Same problem, same app, any pid: one issue. While it stays unresolved it is shown
        // once (tray balloon, tip, webhook); repeats are still logged for the fixer, marked
        // "repeat" with a count. It counts as resolved after ISSUE_OPEN_SECS with no repeat.
        let id = issue_key(key);
        let e = self.issues.entry(id).or_insert((t, 0.0, 0));
        let repeat = e.2 > 0 && t - e.1 < ISSUE_OPEN_SECS;
        if !repeat { e.0 = t; e.2 = 0; }
        e.1 = t;
        e.2 += 1;
        let count = e.2;
        save_issues(&self.dir, &self.issues, t);
        if repeat {
            let line = format!("{{\"t\":\"{}\",\"key\":\"{}\",\"msg\":\"{}\",\"repeat\":{}}}", iso(t), esc(key), esc(msg), count);
            append_capped(&self.dir.join("alerts.jsonl"), &line, ALERT_CAP);
            return;
        }
        let line = format!("{{\"t\":\"{}\",\"key\":\"{}\",\"msg\":\"{}\"}}", iso(t), esc(key), esc(msg));
        ALERTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.last_alert_t = t;
        self.last_alert_msg = msg.to_string();
        self.alert_times.push_back(t);
        append_capped(&self.dir.join("alerts.jsonl"), &line, ALERT_CAP);
        if !self.quiet { println!("ALERT {} {}", iso(t), msg); }
        if let Some(u) = fs::read_to_string(self.dir.join("webhook.txt")).ok().map(|s| s.trim().to_string()).filter(|s| s.starts_with("http")) {
            let body = format!("{{\"source\":\"snifrig\",\"host\":\"{}\",\"t\":\"{}\",\"key\":\"{}\",\"msg\":\"{}\"}}", esc(&std::env::var("COMPUTERNAME").unwrap_or_default()), iso(t), esc(key), esc(msg));
            post_json(&u, &body);
            self.rebase = true;
        }
    }
}

impl Mon {
    /// One sampling cycle. Returns false if the self-budget guard tripped (caller must exit).
    fn step(&mut self) -> bool {
        self.cycle += 1;
        let t = now();
        let g = read_glob();
        let procs = read_procs(&mut self.buf).unwrap_or_default();
        let mut tags = read_tags(&mut self.buf).unwrap_or_default();

        for (k, v) in [("commit", g.commit_mb), ("avail", g.avail_mb), ("paged", g.paged_mb), ("nonpaged", g.nonpaged_mb),
                       ("handles", g.handles), ("procs", g.procs), ("threads", g.threads)] {
            self.put(format!("g:{}", k), t, v);
        }
        // allocation counters on Proc/Toke tags are cumulative: their delta is the true spawn rate,
        // including processes too short-lived for any snapshot to see.
        for want in ["Proc", "Toke"] {
            if let Some(tg) = tags.iter().find(|x| x.name == want) {
                if let Some(&p) = self.prev_alloc.get(want) {
                    let rate = tg.allocs.saturating_sub(p) as f64 * 60.0 / self.interval;
                    self.put(format!("g:{}_per_min", want), t, rate);
                }
                self.prev_alloc.insert(want.to_string(), tg.allocs);
            }
        }
        self.tag_live.clear();
        top_n(&mut tags, 50, |x| x.bytes as f64);
        self.top_tags = tags.iter().take(5).map(|x| (x.name.clone(), mb(x.bytes))).collect();
        for tg in &tags {
            self.tag_live.insert(tg.name.clone(), tg.live);
            self.put(format!("tag:{}", tg.name), t, mb(tg.bytes));
        }

        let own = procs.iter().find(|p| p.pid == std::process::id()).cloned();
        let ft_now = (t * 1e7) as u64 + 116_444_736_000_000_000;
        let horizon = (self.interval * 2.0 * 1e7) as u64;
        let names: HashMap<u32, &str> = procs.iter().map(|p| (p.pid, p.name.as_str())).collect();
        let mut kids: HashMap<String, u32> = HashMap::new();
        for p in &procs {
            if p.pid > 4 && ft_now.saturating_sub(p.created) < horizon {
                *kids.entry(names.get(&p.ppid).map(|s| s.to_string()).unwrap_or_else(|| format!("pid{}", p.ppid))).or_insert(0) += 1;
            }
        }
        self.young = kids.into_iter().collect();
        top_n(&mut self.young, 5, |x| x.1 as f64);
        // Spawn churn by owner: each process started since the last cycle is charged to its owner
        // (leak::owner_of), so one parent's churn is one series however many children it starts.
        let table: HashMap<u32, leak::Anc> = procs.iter().map(|p| (p.pid, leak::Anc { ppid: p.ppid, name: p.name.clone(), age: ft_now.saturating_sub(p.created) as f64 / 1e7 })).collect();
        let mut per: HashMap<String, (u32, HashMap<String, u32>)> = HashMap::new();
        for p in procs.iter().filter(|p| p.pid > 4 && ft_now.saturating_sub(p.created) < horizon && !self.counted.contains(&(p.pid, p.created))) {
            if let Some((opid, oname)) = leak::owner_of(p.ppid, &table) {
                let e = per.entry(leak::spawn_key(oname, opid)).or_insert_with(|| (opid, HashMap::new()));
                *e.1.entry(p.name.clone()).or_insert(0) += 1;
            }
        }
        self.counted = procs.iter().filter(|p| ft_now.saturating_sub(p.created) < horizon).map(|p| (p.pid, p.created)).collect();
        let keys: HashSet<String> = self.churn.keys().chain(per.keys()).cloned().collect();
        for k in keys {
            let (opid, m) = per.remove(&k).unwrap_or_else(|| (self.churn.get(&k).map_or(0, |x| x.0), HashMap::new()));
            if !table.contains_key(&opid) { self.churn.remove(&k); continue; } // owner exited
            let total: u32 = m.values().sum();
            let e = self.churn.entry(k.clone()).or_insert_with(|| (opid, leak::Kids::default()));
            e.1.push(m);
            if e.1.idle() { self.churn.remove(&k); continue; } // nothing started in an hour: stop tracking
            self.put(k, t, total as f64 * 60.0 / self.interval);
        }

        let mut by_h: Vec<&Proc> = procs.iter().collect();
        top_n(&mut by_h, 25, |p| p.handles as f64);
        let hs: Vec<(String, f64)> = by_h.iter().map(|p| (format!("ph:{}#{}", p.name, p.pid), p.handles as f64)).collect();
        let mut by_m: Vec<&Proc> = procs.iter().collect();
        top_n(&mut by_m, 25, |p| p.private as f64);
        let ms: Vec<(String, f64)> = by_m.iter().map(|p| (format!("pm:{}#{}", p.name, p.pid), mb(p.private))).collect();
        for (k, v) in hs.into_iter().chain(ms) { self.put(k, t, v); }

        // Windows-slowdown evidence: per-process CPU % of the whole machine since the last cycle.
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) as f64;
        let dt = t - self.cpu_t;
        let mut sp: Vec<(u32, String, f64)> = Vec::new();
        let mut hs_in: Vec<cpuhog::Sample> = Vec::new();
        if self.cpu_t > 0.0 && dt > 0.5 {
            for p in procs.iter().filter(|p| p.pid > 4) {
                if let Some(&c0) = self.cpu_prev.get(&p.pid) {
                    let d = p.cpu.saturating_sub(c0) as f64 / 1e7;
                    let pct = d / dt / cores * 100.0;
                    if pct >= 0.5 { sp.push((p.pid, p.name.clone(), pct)); }
                    hs_in.push(cpuhog::Sample { pid: p.pid, name: p.name.clone(), created: p.created, delta_s: d, total_s: p.cpu as f64 / 1e7 });
                }
            }
            let total: f64 = sp.iter().map(|x| x.2).sum();
            self.busy_streak = if total >= 60.0 { self.busy_streak + 1 } else { 0 };
            self.total_cpu_pct = if self.busy_streak >= 3 { Some(total) } else { None };
        }
        self.cpu_prev.clear();
        self.cpu_prev.extend(procs.iter().map(|p| (p.pid, p.cpu)));
        self.cpu_t = t;
        for ev in self.slow.sample(t, &sp) {
            append_capped(&self.dir.join("slowdown.jsonl"), &ev.json(), SLOW_CAP);
            self.recent_slow.push_back((t, ev.kind.to_string()));
            self.alert(t, &format!("slow:{}", ev.kind), &ev.msg());
        }
        if !hs_in.is_empty() {
            for h in self.cpuhog.update(t, dt, &hs_in, &dupes::hhmm) { self.alert(t, &h.key, &h.msg); }
        }
        let alerts = self.evaluate(&g, t);
        for (k, m) in alerts { self.alert(t, &k, &m); }
        let dir = self.dir.clone();
        for (k, m) in self.dup_det.check(t, &dir, &procs) { self.alert(t, &k, &m); }
        let vm_gb = procs.iter().filter(|p| p.name.eq_ignore_ascii_case("vmmemWSL")).map(|p| p.private as f64 / 1073741824.0).sum::<f64>();
        if let Some((k, m)) = self.wsl.tick(t, vm_gb, &dir, &iso) { self.alert(t, &k, &m); }
        self.log_cycle(t, &g);
        self.write_status(t, &g);
        if self.cycle % 30 == 0 {
            let c = self.cycle;
            self.series.retain(|_, s| c - s.last_seen < 120);
        }
        self.self_guard(t, own)
    }
}

impl Mon {
    fn last(&self, k: &str) -> f64 { self.series.get(k).and_then(|s| s.v.back().map(|x| x.1)).unwrap_or(0.0) }

    fn evaluate(&mut self, g: &Glob, t: f64) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let spawn = self.last("g:Proc_per_min");
        if spawn >= 120.0 && t - self.last_burst > 600.0 { self.spawner = burst(&mut self.buf); self.last_burst = t; }
        let mut young = self.young.iter().map(|(n, c)| format!("{}x{}", n, c)).collect::<Vec<_>>().join(", ");
        if !self.spawner.is_empty() && spawn >= 120.0 { young.push_str(". "); young.push_str(&self.spawner); }
        for (k, s) in self.series.iter_mut() {
            let Some((_, unit, what)) = leak::rule(k) else { continue };
            let (learned, hit) = leak::judge(k, s, &mut self.loads, t);
            if learned { self.loads.save(&self.dir); }
            let Some((slope, up, n, cur)) = hit else { continue };
            let mut m = if k.starts_with("sp:") {
                let kids = self.churn.get(k).map(|x| x.1.top()).unwrap_or_default();
                leak::churn_card(leak::owner_name(k).unwrap_or(k.as_str()), slope, up, n, &kids)
            } else if let Some(tg) = k.strip_prefix("tag:") {
                pooltag::card_head(tg, slope, &pooltag::owner(tg))
            } else {
                format!("{} {} growing {:.0} {} (now {:.0}, {} samples, {:.0}% steps up).", what, k, slope, unit, cur, n, up * 100.0)
            };
            if let Some(tg) = k.strip_prefix("tag:") {
                m.push(' '); m.push_str(tag_hint(tg));
                if let Some(l) = self.tag_live.get(tg) { m.push_str(&format!(" Live allocations: {}.", l)); }
            }
            if leak::program(k).is_some() && slope >= 5_000.0 { m.push_str(" If this is an AI app loading its models, snifrig learns its size once it levels off and stops calling it a leak."); }
            if !k.starts_with("sp:") { m.push_str(&format!(" Spawn rate {:.0} procs/min. Parents of newest processes: {}.", spawn, young)); }
            out.push((k.clone(), m));
        }
        let due = |c: &HashMap<String, f64>, k: &str| t - c.get(k).copied().unwrap_or(0.0) >= REALERT_SECS;
        if g.avail_mb < 1024.0 && due(&self.cool, "avail") {
            self.cool.insert("avail".into(), t);
            out.push(("x:avail".into(), format!("only {:.0} MB of {:.0} MB RAM available. Restart the largest growing process listed in the log.", g.avail_mb, g.total_mb)));
        }
        let pct = if g.limit_mb > 0.0 { g.commit_mb / g.limit_mb * 100.0 } else { 0.0 };
        if pct >= 90.0 && due(&self.cool, "commit") {
            self.cool.insert("commit".into(), t);
            out.push(("x:commit".into(), format!("commit charge {:.0}% of limit ({:.0}/{:.0} MB). Apps will start failing allocations; grow the page file or restart the biggest process.", pct, g.commit_mb, g.limit_mb)));
        }
        let big: Vec<(String, f64)> = self.top_tags.iter().filter(|x| x.1 >= 1024.0).cloned().collect();
        for (n, v) in big {
            let key = format!("big:{}", n);
            if due(&self.cool, &key) {
                self.cool.insert(key.clone(), t);
                out.push((key, format!("Kernel memory tagged {} holds {:.0} MB. {} {}", n.trim_end(), v, pooltag::owner(&n), tag_hint(&n))));
            }
        }
        out
    }

    fn log_cycle(&self, t: f64, g: &Glob) {
        let tags = self.top_tags.iter().map(|(n, v)| format!("[\"{}\",{:.1}]", esc(n), v)).collect::<Vec<_>>().join(",");
        let line = format!(
            "{{\"t\":\"{}\",\"commit_mb\":{:.0},\"avail_mb\":{:.0},\"paged_mb\":{:.0},\"nonpaged_mb\":{:.0},\"handles\":{:.0},\"procs\":{:.0},\"proc_per_min\":{:.1},\"toke_per_min\":{:.1},\"top_tags\":[{}]}}",
            iso(t), g.commit_mb, g.avail_mb, g.paged_mb, g.nonpaged_mb, g.handles, g.procs,
            self.last("g:Proc_per_min"), self.last("g:Toke_per_min"), tags);
        append_capped(&self.dir.join("snifrig.jsonl"), &line, JSONL_CAP);
    }

    /// Small status file the tray reads: level (ok/alert), free RAM, alerts in the last 2 h, newest alert.
    fn make_verdict(&mut self, t: f64, g: &Glob) {
        while self.recent_slow.front().map_or(false, |x| t - x.0 > 900.0) { self.recent_slow.pop_front(); }
        let procs: Vec<verdict::ProcMem> = self.series.iter().filter(|(k, s)| k.starts_with("pm:") && s.last_seen == self.cycle).filter_map(|(k, s)| {
            let (n, pid) = k[3..].rsplit_once('#')?;
            Some(verdict::ProcMem { name: n.to_string(), pid: pid.parse().unwrap_or(0), mb: s.v.back()?.1, growth_mb_h: s.trend(60).map(|x| x.0) })
        }).collect();
        let nl = self.slow.now_line();
        let reads = nl.split("page reads ").nth(1).and_then(|r| r.split('/').next()).and_then(|r| r.trim().parse::<f64>().ok());
        let vram = fs::read_to_string(self.dir.join("snapshot.json")).ok().filter(|s| t - (json_num(s, "unix") as f64) < 600.0).and_then(|s| {
            let v = &s[s.find("\"vram\":{")?..];
            let (u, tt) = (json_num(v, "used_mb") as f64, json_num(v, "total_mb") as f64);
            if tt > 0.0 { Some((u, tt)) } else { None }
        });
        let input = verdict::VerdictInput {
            commit_pct: if g.limit_mb > 0.0 { g.commit_mb / g.limit_mb * 100.0 } else { 0.0 }, avail_mb: g.avail_mb, total_mb: g.total_mb,
            page_reads_per_s: reads, procs, vram_mb: vram, evidence: self.recent_slow.iter().map(|x| x.1.clone()).collect(), dupes: self.dupes.clone(),
            cpu_pct: self.total_cpu_pct, cpu_hogs: self.cpuhog.hot.iter().map(|h| verdict::CpuHog { name: h.name.clone(), pid: h.pid, pct: h.pct, minutes: h.minutes }).collect(),
        };
        self.verdict = verdict::verdict(&input);
    }

    fn write_status(&mut self, t: f64, g: &Glob) {
        self.make_verdict(t, g);
        while self.alert_times.front().map_or(false, |&x| t - x > REALERT_SECS) { self.alert_times.pop_front(); }
        let level = if self.alert_times.is_empty() { "ok" } else { "alert" };
        let msg: String = self.last_alert_msg.chars().take(180).collect();
        let line = format!("{{\"unix\":{:.0},\"level\":\"{}\",\"avail_mb\":{:.0},\"commit_mb\":{:.0},\"alerts_2h\":{},\"last_alert_unix\":{:.0},\"last_alert\":\"{}\",\"paused_until\":{:.0}}}",
            t, level, g.avail_mb, g.commit_mb, self.alert_times.len(), self.last_alert_t, esc(&msg), paused_until(&self.dir));
        let mut line = line;
        line.pop();
        let (sev, hl, cs) = match &self.verdict { Some(v) => (v.severity, v.headline.clone(), v.causes.iter().map(|c| format!("\"{}\"", esc(c))).collect::<Vec<_>>().join(",")), None => (0, String::new(), String::new()) };
        line.push_str(&format!(",\"severity\":{},\"headline\":\"{}\",\"causes\":[{}]}}", sev, esc(&hl), cs));
        let _ = fs::write(self.dir.join("status.json"), line);
    }

    fn self_guard(&mut self, t: f64, own: Option<Proc>) -> bool {
        let o = match own { Some(o) => o, None => return true };
        if let Some((lt, lc)) = self.last_own {
            if t > lt {
                self.own_cpu.push_back(o.cpu.saturating_sub(lc) as f64 / 1e7 / (t - lt) * 100.0);
                if self.own_cpu.len() > 5 { self.own_cpu.pop_front(); }
            }
        }
        self.last_own = Some((t, o.cpu));
        // baseline after cycle 3 and at least 60 s of uptime: PDH leaves two pool threads alive for ~30 s about 25 s after start
        if (self.base.is_none() && self.cycle >= 3 && self.t0.elapsed().as_secs() >= 60) || self.rebase { self.rebase = false; self.base = Some((o.private, o.handles)); self.base_threads = o.threads; }
        let mut why = Vec::new();
        if mb(o.ws) > 48.0 { why.push(format!("working set {:.1} MB over 48", mb(o.ws))); }
        if o.threads > 8 { why.push(format!("{} threads over 8", o.threads)); }
        if let Some((bp, bh)) = self.base {
            if o.threads > self.base_threads + 1 { why.push(format!("threads grew {} -> {}", self.base_threads, o.threads)); }
            if mb(o.private.saturating_sub(bp)) > 8.0 { why.push(format!("private bytes grew {:.1} MB over 8", mb(o.private.saturating_sub(bp)))); }
            if o.handles > bh + 8 { why.push(format!("handles grew {} over 8", o.handles - bh)); }
        }
        // CPU over budget is not a leak in snifrig: on a starved PC (paging, a choking disk) every
        // process's CPU time balloons, snifrig's too. Quitting then (16 Nov: 12:57 and 13:11, right
        // before the crash) leaves the PC unwatched exactly when it matters, so back off instead:
        // check half as often, up to every 10 minutes, and come back down once things calm.
        let mut cpu_over = None;
        if self.interval >= 10.0 && self.own_cpu.len() >= 5 {
            let avg = self.own_cpu.iter().sum::<f64>() / self.own_cpu.len() as f64;
            if avg > 1.0 { cpu_over = Some(avg); }
            else if avg < 0.3 && self.interval > self.base_interval {
                self.interval = (self.interval / 2.0).max(self.base_interval);
                self.own_cpu.clear();
            }
        }
        if why.is_empty() {
            if let Some(avg) = cpu_over {
                if self.interval < MAX_INTERVAL {
                    self.interval = (self.interval * 2.0).min(MAX_INTERVAL);
                    self.own_cpu.clear();
                    let m = format!("self-guard: snifrig's own CPU was {:.1}% (budget 1%), probably because the PC is starved; checking every {:.0} s instead of quitting", avg, self.interval);
                    self.alert(t, "self", &m);
                }
            }
            return true;
        }
        if let Some(avg) = cpu_over { why.push(format!("cpu {:.2}% over 1", avg)); }
        let m = format!("self-guard tripped, exiting: {}", why.join("; "));
        self.alert(t, "self", &m);
        false
    }
}

// ---------- license (UFL 3.7 Unconditional: sections 9 and 10; local records only, no network) ----------
const LIC_VER: &str = "UFL-3.7";
static ALERTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn json_str(s: &str, key: &str) -> Option<String> {
    let pat = format!("\"{}\":\"", key);
    let i = s.find(&pat)? + pat.len();
    Some(s[i..].split('"').next()?.to_string())
}
pub fn json_num(s: &str, key: &str) -> u64 {
    let pat = format!("\"{}\":", key);
    s.find(&pat).map(|i| s[i + pat.len()..].chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse().unwrap_or(0)).unwrap_or(0)
}

fn accepted(dir: &PathBuf) -> bool {
    fs::read_to_string(dir.join("license-accepted.json")).ok().and_then(|s| json_str(&s, "license")).as_deref() == Some(LIC_VER)
}

fn record_acceptance(dir: &PathBuf) {
    let line = format!("{{\"license\":\"{}\",\"scope\":\"Unconditional\",\"notice\":true,\"unix\":{}}}", LIC_VER, now() as u64);
    let _ = fs::write(dir.join("license-accepted.json"), line);
}

/// Section 9 step: an interactive prompt that names the version, or an explicit flag/env naming it.
fn ensure_accepted(dir: &PathBuf, given: Option<String>) -> bool {
    if accepted(dir) { return true; }
    let given = given.or_else(|| std::env::var("SNIFRIG_ACCEPT_LICENSE").ok());
    if given.as_deref() == Some(LIC_VER) { record_acceptance(dir); return true; }
    eprintln!("Snifrig is licensed under the Usufruct License (UFL) 3.7, Operational Scope: Unconditional. The monitor is free for everyone.");
    eprintln!("Notice Screen (UFL Section 2D): the tray shows one short Notice when it starts (at most 8 seconds, once per login, closes on click or Esc, never takes focus). Interactive command-line reports end with one Notice line. You cannot turn the Notice off.");
    eprintln!("The fixer, snifrig-fix, is a separate paid component with its own acceptance step.");
    eprintln!("Full license: LICENSE in the install folder or https://github.com/estejosh/snifrig/blob/main/LICENSE");
    eprintln!("Type exactly `I accept {}` to continue, or run with --accept-license {}:", LIC_VER, LIC_VER);
    let mut line = String::new();
    let ok = std::io::stdin().read_line(&mut line).is_ok() && line.trim() == format!("I accept {}", LIC_VER);
    if ok { record_acceptance(dir); } else { eprintln!("Not accepted. Exiting."); }
    ok
}
fn bump_stats(dir: &PathBuf, cycles: u64) {
    let p = dir.join("stats.json");
    let old = fs::read_to_string(&p).unwrap_or_default();
    let first = json_str(&old, "first_run").unwrap_or_else(|| iso(now()));
    let line = format!("{{\"first_run\":\"{}\",\"last_run\":\"{}\",\"cycles\":{},\"alerts\":{}}}",
        first, iso(now()), json_num(&old, "cycles") + cycles, json_num(&old, "alerts") + ALERTS.swap(0, std::sync::atomic::Ordering::Relaxed));
    let _ = fs::write(&p, line);
}

/// Section 10: a statement built from local records.
fn statement(dir: &PathBuf) {
    let acc = fs::read_to_string(dir.join("license-accepted.json")).unwrap_or_default();
    let st = fs::read_to_string(dir.join("stats.json")).unwrap_or_default();
    let since = match json_num(&acc, "unix") { 0 => json_str(&st, "first_run").unwrap_or_else(|| "(no local record)".into()), u => iso(u as f64) };
    println!("SNIFRIG USAGE STATEMENT (UFL 3.7 section 10)");
    println!("Software: Snifrig   License: {}   Operational Scope: Unconditional", LIC_VER);
    println!("Period covered: {} to {}", since, iso(now()));
    println!("Accepted (local record): {}", if json_str(&acc, "license").as_deref() == Some(LIC_VER) { "yes" } else { "no" });
    println!("Computers measured here: 1 ({})", std::env::var("COMPUTERNAME").unwrap_or_else(|_| "this computer".into()));
    println!("Work processed (kept locally): {} sampling cycles, {} alerts", json_num(&st, "cycles"), json_num(&st, "alerts"));
    println!();
    println!("This statement contains no content of processed data and no identity of any client or customer.");
    println!("Snifrig never sends this anywhere. Send it to the Licensor only on written request, at most once in 12 months.");
}

// ---------- one-shot report ----------
fn rate_h(s: &Series) -> f64 {
    match (s.v.front(), s.v.back()) {
        (Some(a), Some(b)) if b.0 > a.0 => (b.1 - a.1) / (b.0 - a.0) * 3600.0,
        _ => 0.0,
    }
}

fn report(m: &Mon) {
    let l = |k: &str| m.last(k);
    println!("== snifrig report {} ==", iso(now()));
    println!("RAM available {:.0} MB | commit {:.0} MB | paged pool {:.0} MB | nonpaged pool {:.0} MB", l("g:avail"), l("g:commit"), l("g:paged"), l("g:nonpaged"));
    println!("handles {:.0} | processes {:.0} | threads {:.0}", l("g:handles"), l("g:procs"), l("g:threads"));
    println!("spawn rate: {:.0} processes/min, {:.0} tokens/min (kernel allocation counters)", l("g:Proc_per_min"), l("g:Toke_per_min"));
    let mut rows: Vec<(&str, f64, f64)> = m.series.iter().filter(|(k, _)| k.starts_with("tag:")).map(|(k, s)| (&k[4..], s.v.back().map(|x| x.1).unwrap_or(0.0), rate_h(s))).collect();
    top_n(&mut rows, 10, |x| x.1);
    println!("\nTop kernel pool tags (MB now, MB/h over sample window):");
    for (n, v, r) in &rows { println!("  {:<5} {:>9.1} {:>+10.1}", n, v, r); }
    for (pre, title, unit) in [("ph:", "Top handle holders", "handles"), ("pm:", "Top private memory", "MB")] {
        let mut p: Vec<(&str, f64)> = m.series.iter().filter(|(k, _)| k.starts_with(pre)).map(|(k, s)| (&k[3..], s.v.back().map(|x| x.1).unwrap_or(0.0))).collect();
        top_n(&mut p, 10, |x| x.1);
        println!("\n{} ({}):", title, unit);
        for (n, v) in &p { println!("  {:<32} {:>10.0}", n, v); }
    }
    println!("\nWindows slowdowns:");
    println!("  now: {}", m.slow.now_line());
    let sl = slowdown::summarize(&m.dir);
    if sl.is_empty() { println!("  none recorded in the last 24 hours."); }
    for x in sl { println!("  - {}", x); }
    println!("\nFindings:");
    let mut found = 0;
    if l("g:avail") < 1024.0 { found += 1; println!("  - low RAM: {:.0} MB available. Restart the largest process above.", l("g:avail")); }
    for (n, v, r) in &rows {
        if *v >= 1024.0 { found += 1; println!("  - tag {} holds {:.0} MB. {}", n, v, tag_hint(n)); }
        else if *r >= 25.0 { found += 1; println!("  - tag {} growing about {:.0} MB/h during the sample (short window, confirm with a longer run). {}", n, r, tag_hint(n)); }
    }
    if l("g:Proc_per_min") > 120.0 { found += 1; println!("  - {:.0} processes/min is a heavy spawn rate; each spawn costs kernel token and process objects. Newest-process parents: {}", l("g:Proc_per_min"), m.young.iter().map(|(n, c)| format!("{}x{}", n, c)).collect::<Vec<_>>().join(", ")); }
    for (d, free, tot) in disks() { if tot > 0.0 && free / tot < 0.10 { found += 1; println!("  - disk {} has {:.0} of {:.0} GB free", d, free, tot); } }
    if found == 0 { println!("  none"); }
}

fn usage() {
    println!("snifrig - low-footprint Windows leak monitor (UFL 3.7, Operational Scope: Unconditional)\n");
    println!("  snifrig --once [--sample SECS]     print a report now (2 samples, default 10 s apart)");
    println!("  snifrig [--interval SECS]          watch loop (default 60), alerts to alerts.jsonl");
    println!("  snifrig slowdown [--dir PATH]      summarize evidence of Windows slowing this PC (last 24 h)");
    println!("  snifrig report [--days N]          what slowed this PC down, and what snifrig fix did or would do (default 7 days)");
    println!("  snifrig install                    start at login (hidden monitor + tray icon), start now");
    println!("  snifrig pause [MIN]                pause fixing (default 60 min); monitoring continues");
    println!("  snifrig resume                     resume fixing");
    println!("  snifrig run [--name X] -- CMD      run a heavy job when it is its turn (also: can-i-start, queue)");
    println!("  snifrig webhook URL|off            POST alerts as JSON to URL (opt-in, e.g. n8n)");
    println!("  snifrig uninstall                  remove login startup and stop the monitor");
    println!("  snifrig license accept             record acceptance of {}", LIC_VER);
    println!("  snifrig license statement          print a usage statement from local records");
    println!("options: --dir PATH  --cycles N  --accept-license {}  (or env SNIFRIG_ACCEPT_LICENSE)", LIC_VER);
}

pub fn default_dir() -> PathBuf {
    std::env::var("LOCALAPPDATA").map(|p| PathBuf::from(p).join("snifrig")).unwrap_or_else(|_| PathBuf::from("data"))
}

pub fn run() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let flag = |n: &str| a.iter().position(|x| x == n).and_then(|i| a.get(i + 1)).cloned();
    let has = |n: &str| a.iter().any(|x| x == n);
    // Before --help: the command after `run --` may carry its own flags.
    if let Some(code) = crate::queue::cli(&a) { std::process::exit(code); }
    if let Some(code) = crate::fullstop::cli(&a) { std::process::exit(code); }
    if let Some(code) = crate::reserve::cli(&a) { std::process::exit(code); }
    if has("--help") || has("-h") || a.first().map(|s| s == "help").unwrap_or(false) { usage(); return; }
    let dir = flag("--dir").map(PathBuf::from).unwrap_or_else(default_dir);
    let _ = fs::create_dir_all(&dir);
    let given = flag("--accept-license");
    if a.first().map(|s| s.as_str()) == Some("license") {
        match a.get(1).map(|s| s.as_str()) {
            Some("accept") => { if ensure_accepted(&dir, given) { println!("Recorded acceptance of {}.", LIC_VER); } else { std::process::exit(1); } }
            Some("statement") => statement(&dir),
            _ => usage(),
        }
        return;
    }
    match a.first().map(|s| s.as_str()) {
        Some("--snapshot") | Some("snapshot") => { snapshot(&dir); return; }
        Some("--gpu-probe") => { gpu_throttle::probe(&dir); return; }
        Some("pause") => { let m: f64 = a.get(1).and_then(|x| x.parse().ok()).unwrap_or(60.0); let u = now_unix() + m * 60.0; let _ = fs::write(dir.join("mode.json"), format!("{{\"paused_until\":{:.0}}}", u)); println!("fixing paused for {:.0} min. monitoring continues.", m); return; }
        Some("resume") => { let _ = fs::remove_file(dir.join("mode.json")); println!("fixing resumed."); return; }
        Some("webhook") => { match a.get(1) { Some(u) if u.starts_with("http") => { let _ = fs::write(dir.join("webhook.txt"), u); println!("webhook saved. test post: {}", if post_json(u, &format!("{{\"source\":\"snifrig\",\"host\":\"{}\",\"t\":\"{}\",\"key\":\"webhook-test\",\"msg\":\"webhook test: alerts from this PC will arrive here\"}}", esc(&std::env::var("COMPUTERNAME").unwrap_or_default()), iso(now()))) { "ok" } else { "failed" }); } Some(x) if x == "off" => { let _ = fs::remove_file(dir.join("webhook.txt")); println!("webhook removed."); } _ => println!("usage: snifrig webhook URL|off") } return; }
        Some("send-report") => { send_report(&dir, a.iter().any(|x| x == "--yes")); return; }
        Some("report") => { let days = flag("--days").and_then(|d| d.parse::<f64>().ok()).filter(|d| *d > 0.0).unwrap_or(7.0); print!("{}", report::run(&dir, days)); println!("\nNotice: {}", notice::NOTICE_TEXT); return; }
        Some("slowdown") => { let l = slowdown::summarize(&dir); if l.is_empty() { println!("No Windows slowdowns recorded in the last 24 hours."); } else { for x in l { println!("{}", x); } } return; }
        Some("disk") => {
            // The free scan: duplicate AI models, and virtual disks that never shrink.
            let (dup, vd) = disk::scan(&dir);
            println!("Duplicate model files: {} could be freed by keeping one copy per drive.", junk::human(dup));
            println!("Virtual disks (WSL, Docker): {} could be given back.", junk::human(vd));
            println!("Details: {}. snifrig fix links the copies (undo for 7 days) and shrinks the disks when you are away.", dir.join(disk::REPORT).display());
            return;
        }
        Some("drivers") => {
            // The free scan: devices with problems, and driver updates from the manufacturers.
            match drivers::scan(&dir) {
                Ok(s) => { for l in drivers::summary(&s, drivers::gpu_choice(&dir)) { println!("{}", l); } println!("snifrig fix installs the ready updates while you are away: a restore point first, one at a time, and the old driver comes back if a device has problems."); }
                Err(e) => println!("The driver scan did not work: {}", e),
            }
            return;
        }
        Some("junk") => {
            // The free scan: what takes space for nothing. Cleaning it (with undo) is snifrig fix.
            let total = junk::scan(&dir);
            println!("Found {} you could free. Details: {}", junk::human(total), dir.join(junk::REPORT).display());
            println!("snifrig fix cleans it safely: everything can be undone for 7 days.");
            return;
        }
        Some("install") => { install(&dir, given); return; }
        Some("uninstall") => { uninstall(&dir); return; }
        _ => {}
    }
    if !ensure_accepted(&dir, given) { std::process::exit(1); }

    unsafe {
        SetPriorityClass(GetCurrentProcess(), IDLE_PRIORITY_CLASS);
        SetPriorityClass(GetCurrentProcess(), 0x0010_0000); // PROCESS_MODE_BACKGROUND_BEGIN: lowers IO and memory priority too
    }
    if a.first().map(|s| s.as_str()) == Some("why") {
        let st = fs::read_to_string(dir.join("status.json")).unwrap_or_default();
        let live = monitor_running(&dir) && json_str(&st, "headline").is_some();
        let (head, causes) = if live { (json_str(&st, "headline").unwrap_or_default(), verdict::causes_from_status(&st)) } else {
            let mut m = Mon::new(dir.clone(), 5.0, true);
            m.step();
            std::thread::sleep(Duration::from_secs(5));
            m.step();
            m.verdict.as_ref().map(|v| (v.headline.clone(), v.causes.clone())).unwrap_or_default()
        };
        if head.is_empty() { println!("Nothing is slowing your PC down right now."); } else {
            println!("{}", head);
            for (i, c) in causes.iter().enumerate() { println!("  {}. {}", i + 1, c); }
        }
        return;
    }
    if has("--once") {
        let secs: f64 = flag("--sample").and_then(|s| s.parse().ok()).unwrap_or(10.0f64).max(1.0);
        let mut m = Mon::new(dir.clone(), secs, true);
        m.step();
        std::thread::sleep(Duration::from_secs_f64(secs));
        m.step();
        report(&m);
        bump_stats(&dir, 2);
        if !has("--quiet") && !has("--json") && std::io::IsTerminal::is_terminal(&std::io::stdout()) { println!("\nNotice: {}", notice::NOTICE_TEXT); }
        return;
    }

    let name: Vec<u16> = "Global\\snifrig-monitor".encode_utf16().chain(Some(0)).collect();
    let _mutex = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    if unsafe { GetLastError() } == 183 { eprintln!("snifrig is already running."); std::process::exit(1); }

    crate::machinestate::start(dir.clone());
    let _ = fs::remove_file(dir.join("stop")); // a stale stop request must not kill a fresh start
    let interval: f64 = flag("--interval").and_then(|s| s.parse().ok()).unwrap_or(60.0f64).max(1.0);
    let max_cycles: u64 = flag("--cycles").and_then(|s| s.parse().ok()).unwrap_or(u64::MAX);
    // The Ferryman dashboard reaches snifrig through this loopback status page (app protocol).
    let port = flag("--port").and_then(|s| s.parse().ok())
        .or_else(|| std::env::var("SNIFRIG_PORT").ok().and_then(|s| s.parse().ok()))
        .unwrap_or(crate::status_page::PORT);
    if !crate::status_page::start(dir.clone(), port) {
        eprintln!("snifrig: status page not started: 127.0.0.1:{} is taken (another snifrig, or set --port / SNIFRIG_PORT). Monitoring goes on.", port);
    }
    let mut m = Mon::new(dir.clone(), interval, false);
    let mut next_at = Instant::now();
    let mut k: u64 = 0;
    let mut ok = true;
    while k < max_cycles {
        ok = m.step();
        k += 1;
        if k % 30 == 0 { bump_stats(&dir, 30); }
        if !ok { break; }
        // m.interval, not the start value: the self-guard backs off on a starved PC instead of quitting.
        next_at += Duration::from_secs_f64(m.interval);
        if next_at < Instant::now() { next_at = Instant::now(); }
        let next = next_at;
        let stop = dir.join("stop");
        while Instant::now() < next && !stop.exists() {
            std::thread::sleep(Duration::from_millis(500).min(next.saturating_duration_since(Instant::now())));
        }
        if stop.exists() { let _ = fs::remove_file(&stop); break; }
    }
    bump_stats(&dir, k % 30);
    if !ok { std::process::exit(2); }
}

// ---------- install / uninstall (Windows: per-user login autostart, no admin, no service) ----------
use std::os::windows::process::CommandExt;
use windows_sys::Win32::System::Registry::{RegDeleteKeyValueW, RegDeleteTreeW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_DWORD, REG_SZ};

const UNINSTALL_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\snifrig";

/// Show snifrig in Settings > Apps (per user, no admin), with Uninstall wired to `snifrig uninstall`.
fn apps_entry(bin: &PathBuf, dir: &PathBuf) {
    let k = wide(UNINSTALL_KEY);
    let s = |name: &str, v: &str| { let (n, v) = (wide(name), wide(v)); unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, k.as_ptr(), n.as_ptr(), REG_SZ, v.as_ptr() as *const _, (v.len() * 2) as u32); } };
    let d = |name: &str, v: u32| { let n = wide(name); unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, k.as_ptr(), n.as_ptr(), REG_DWORD, &v as *const u32 as *const _, 4); } };
    let icon = if bin.join("snifrig-app.exe").exists() { bin.join("snifrig-app.exe") } else { bin.join("snifrig.exe") };
    s("DisplayName", "snifrig");
    s("DisplayVersion", env!("CARGO_PKG_VERSION"));
    s("Publisher", "snifrig");
    s("DisplayIcon", &icon.display().to_string());
    s("InstallLocation", &bin.display().to_string());
    s("UninstallString", &format!("\"{}\" uninstall --dir \"{}\"", bin.join("snifrig.exe").display(), dir.display()));
    s("URLInfoAbout", "https://github.com/estejosh/snifrig");
    d("NoModify", 1);
    d("NoRepair", 1);
    let kb: u64 = fs::read_dir(bin).map(|r| r.flatten().filter_map(|e| e.metadata().ok()).map(|m| m.len()).sum::<u64>() / 1024).unwrap_or(0);
    d("EstimatedSize", kb as u32);
}

const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
fn wide(s: &str) -> Vec<u16> { s.encode_utf16().chain(Some(0)).collect() }

fn set_run(name: &str, cmd: &str) -> bool {
    let (k, n, v) = (wide(RUN_KEY), wide(name), wide(cmd));
    unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, k.as_ptr(), n.as_ptr(), REG_SZ, v.as_ptr() as *const _, (v.len() * 2) as u32) == 0 }
}

fn del_run(name: &str) {
    let (k, n) = (wide(RUN_KEY), wide(name));
    unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, k.as_ptr(), n.as_ptr()) };
}

/// Start a program with no console window, detached from this one (DETACHED_PROCESS | CREATE_NO_WINDOW).
fn spawn_detached(exe: &PathBuf, dir: &PathBuf) {
    use std::process::Stdio;
    // null stdio so the child never holds the caller's output pipe open
    let _ = std::process::Command::new(exe).arg("--dir").arg(dir).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
        .creation_flags(0x0000_0008 | 0x0800_0000).spawn();
}

fn monitor_running(dir: &PathBuf) -> bool {
    let s = fs::read_to_string(dir.join("status.json")).unwrap_or_default();
    let u = json_num(&s, "unix") as f64;
    u > 0.0 && now() - u < 180.0
}

/// Create or remove the Start menu entry for the window (per user, no admin).
fn start_menu_shortcut(target: &PathBuf, create: bool) {
    use std::os::windows::process::CommandExt;
    let Some(appdata) = std::env::var_os("APPDATA") else { return };
    let lnk = PathBuf::from(appdata).join("Microsoft\\Windows\\Start Menu\\Programs\\snifrig.lnk");
    if !create { let _ = fs::remove_file(&lnk); return; }
    let ps = format!("$s=(New-Object -ComObject WScript.Shell).CreateShortcut('{}'); $s.TargetPath='{}'; $s.IconLocation='{}' + ',0'; $s.Description='snifrig: keeps your PC fast'; $s.Save()",
        lnk.display().to_string().replace('\'', "''"), target.display().to_string().replace('\'', "''"), target.display().to_string().replace('\'', "''"));
    let _ = std::process::Command::new("powershell").args(["-NoProfile", "-NonInteractive", "-Command", &ps]).creation_flags(0x0800_0000).status();
}

fn install(dir: &PathBuf, given: Option<String>) {
    if !ensure_accepted(dir, given) { std::process::exit(1); }
    // The Ferryman dashboard finds this app by its manifest (Ferryman app protocol). Write it
    // beside the data so the user's Ferryman can add it with no setup; the monitor also serves
    // it at /.well-known/ferryman-app.json while it runs.
    if let Err(e) = fs::write(dir.join("ferryman-app.json"), include_str!("../ferryman-app.json")) {
        // Optional: the dashboard can still find snifrig through its repo or the served copy.
        eprintln!("Could not write the Ferryman app manifest (optional, install goes on): {}", e);
    }
    let here = match std::env::current_exe() { Ok(p) => p, Err(_) => { eprintln!("cannot find own location"); std::process::exit(1) } };
    let sd = here.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    let bin = dir.join("bin");
    let _ = fs::create_dir_all(&bin);
    if monitor_running(dir) {
        let _ = fs::write(dir.join("stop"), "1"); // ask the running monitor to exit
        for _ in 0..40 { if !dir.join("stop").exists() { break; } std::thread::sleep(Duration::from_millis(500)); }
        let _ = fs::remove_file(dir.join("stop"));
    }
    let _ = fs::write(dir.join("stop-tray"), "1"); // and the tray, so its exe can be replaced
    for _ in 0..40 { if !dir.join("stop-tray").exists() { break; } std::thread::sleep(Duration::from_millis(500)); } // tray checks every 15 s
    std::thread::sleep(Duration::from_millis(700));
    let _ = fs::remove_file(dir.join("stop-tray"));
    let mut failed = false;
    for n in ["snifrig.exe", "snifrigd.exe", "snifrig-tray.exe"] {
        let (from, to) = (sd.join(n), bin.join(n));
        if from == to { continue; }
        if let Err(e) = fs::copy(&from, &to) { eprintln!("could not copy {}: {}", n, e); failed = true; }
    }
    if let Some(lic) = sd.parent().and_then(|p| p.parent()).map(|r| r.join("LICENSE")).filter(|p| p.exists()) { let _ = fs::copy(&lic, bin.join("LICENSE")); } // so the acceptance text's reference is true
    let mut fix = false; // optional, separately licensed fixer: install it only if it was built next to us
    let fsrc = sd.join("snifrig-fix.exe");
    if fsrc.exists() && fsrc != bin.join("snifrig-fix.exe") {
        let _ = fs::write(dir.join("stop-fix"), "1");
        std::thread::sleep(Duration::from_secs(3));
        let _ = fs::remove_file(dir.join("stop-fix"));
        match fs::copy(&fsrc, bin.join("snifrig-fix.exe")) { Ok(_) => fix = true, Err(e) => eprintln!("could not copy snifrig-fix.exe: {}", e) }
    }
    // The window is optional too: copy it if it was built here, and add a Start menu entry.
    // The frame-rate helper (opt-in; only used after `snifrig-fix frames on`).
    let frs = sd.join("snifrig-frames.exe");
    if frs.exists() && frs != bin.join("snifrig-frames.exe") {
        // An older frame helper may still be running from here: then the new one waits beside it
        // and snifrig-fix frames on puts it in place.
        if fs::copy(&frs, bin.join("snifrig-frames.exe")).is_err() { let _ = fs::copy(&frs, bin.join("snifrig-frames.exe.new")); }
    }
    let msrc = sd.join("snifrig-mcp.exe");
    if msrc.exists() && msrc != bin.join("snifrig-mcp.exe") {
        if let Err(e) = fs::copy(&msrc, bin.join("snifrig-mcp.exe")) { eprintln!("could not copy snifrig-mcp.exe (close AI apps using it and run install again): {}", e); }
    }
    let asrc = sd.join("snifrig-app.exe");
    if asrc.exists() && asrc != bin.join("snifrig-app.exe") {
        if let Err(e) = fs::copy(&asrc, bin.join("snifrig-app.exe")) { eprintln!("could not copy snifrig-app.exe (close the snifrig window and run install again): {}", e); }
    }
    if bin.join("snifrig-app.exe").exists() { start_menu_shortcut(&bin.join("snifrig-app.exe"), true); }
    if failed { eprintln!("Install stopped. Build all three programs first (cargo build --release) and run install from that folder."); std::process::exit(1); }
    let q = |n: &str| format!("\"{}\" --dir \"{}\"", bin.join(n).display(), dir.display());
    if !(set_run("Snifrig", &q("snifrigd.exe")) && set_run("SnifrigTray", &q("snifrig-tray.exe"))) {
        eprintln!("Could not write the login startup entries."); std::process::exit(1);
    }
    apps_entry(&bin, dir);
    if fix && set_run("SnifrigFix", &q("snifrig-fix.exe")) { let _ = fs::remove_file(dir.join("stop-fix")); spawn_detached(&bin.join("snifrig-fix.exe"), dir); }
    spawn_detached(&bin.join("snifrigd.exe"), dir);
    spawn_detached(&bin.join("snifrig-tray.exe"), dir);
    println!("Installed. Snifrig now starts at login (hidden monitor + tray icon) and is running.");
    println!("Programs: {}", bin.display());
    println!("Data and alerts: {}", dir.display());
    println!("Remove with: snifrig uninstall");
}

fn uninstall(dir: &PathBuf) {
    // Jobs snifrig took over from Windows: ask whether Windows Task Scheduler should run them
    // again (recommended), so nothing silently stops running when snifrig is gone.
    let fix = dir.join("bin").join("snifrig-fix.exe");
    let moved: Vec<String> = fs::read_to_string(dir.join("jobs.txt")).unwrap_or_default().lines()
        .filter_map(|l| l.trim().strip_prefix("from_task =").map(|t| t.trim().trim_start_matches('\\').to_string())).collect();
    if fix.exists() && !moved.is_empty() && !dir.join("jobs-in-windows").exists() {
        #[link(name = "user32", kind = "raw-dylib")]
        extern "system" { fn MessageBoxW(h: isize, text: *const u16, title: *const u16, flags: u32) -> i32; }
        let shown: Vec<&str> = moved.iter().take(6).map(|s| s.as_str()).collect();
        let more = if moved.len() > 6 { format!(" and {} more", moved.len() - 6) } else { String::new() };
        let text = format!("snifrig runs {} of your scheduled tasks ({}{}).\n\nGive them back to Windows Task Scheduler so they keep running after snifrig is gone?\n\nRecommended: Yes.\nNo: they stop running until you turn them back on in Task Scheduler.", moved.len(), shown.join(", "), more);
        // MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON1 | MB_SETFOREGROUND (you started the uninstall)
        let yes = unsafe { MessageBoxW(0, wide(&text).as_ptr(), wide("Uninstall snifrig").as_ptr(), 0x4 | 0x20 | 0x0 | 0x1_0000) } == 6;
        if yes {
            use std::os::windows::process::CommandExt;
            let _ = std::process::Command::new(&fix).arg("--dir").arg(dir).args(["jobs", "handback"]).creation_flags(0x0800_0000).status();
            let _ = std::process::Command::new(&fix).arg("--dir").arg(dir).args(["jobs", "handback-admin"]).creation_flags(0x0800_0000).status();
            println!("Your scheduled tasks are back in Windows Task Scheduler.");
        } else {
            println!("Your scheduled tasks stay off in Windows. Turn them on in Task Scheduler, or run: snifrig-fix jobs undo-import");
        }
    }
    start_menu_shortcut(&dir.join("bin").join("snifrig-app.exe"), false);
    del_run("Snifrig");
    del_run("SnifrigTray");
    del_run("SnifrigFix");
    let k = wide(UNINSTALL_KEY);
    unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, k.as_ptr()); }
    let _ = fs::write(dir.join("stop-fix"), "1");
    let _ = fs::write(dir.join("stop"), "1");
    let _ = fs::write(dir.join("stop-tray"), "1");
    println!("Login startup removed. The monitor and tray exit within a minute.");
    println!("Your data stays in {} (delete that folder to remove it).", dir.display());
}

// ---------- spawner attribution ----------
// When the spawn rate spikes, watch the process table every 200 ms for ~5 s and name who is creating processes.
#[link(name = "ntdll", kind = "raw-dylib")]
extern "system" {
    fn NtQueryInformationProcess(h: *mut core::ffi::c_void, class: u32, out: *mut u8, len: u32, ret: *mut u32) -> i32;
}
use std::collections::HashSet;
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows_sys::Win32::System::Threading::OpenProcess;

/// Command line of a same-user process (read from its PEB). None if it cannot be read.
fn cmdline(pid: u32) -> Option<String> {
    unsafe {
        let h = OpenProcess(0x0400 | 0x0010, 0, pid); // QUERY_INFORMATION | VM_READ
        if h.is_null() { return None; }
        let rd = |addr: usize, buf: &mut [u8]| -> bool {
            let mut n = 0usize;
            ReadProcessMemory(h, addr as *const _, buf.as_mut_ptr() as *mut _, buf.len(), &mut n) != 0 && n == buf.len()
        };
        let r = (|| {
            let (mut pbi, mut ret) = ([0u8; 48], 0u32);
            if NtQueryInformationProcess(h, 0, pbi.as_mut_ptr(), 48, &mut ret) != 0 { return None; }
            let peb = u64::from_le_bytes(pbi[8..16].try_into().ok()?) as usize;
            if peb == 0 { return None; }
            let mut p8 = [0u8; 8];
            if !rd(peb + 0x20, &mut p8) { return None; }
            let params = u64::from_le_bytes(p8) as usize;
            let mut us = [0u8; 16];
            if !rd(params + 0x70, &mut us) { return None; }
            let len = u16::from_le_bytes([us[0], us[1]]) as usize;
            let ptr = u64::from_le_bytes(us[8..16].try_into().ok()?) as usize;
            if len == 0 || len > 4096 || ptr == 0 { return None; }
            let mut b = vec![0u8; len];
            if !rd(ptr, &mut b) { return None; }
            let w: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
            Some(String::from_utf16_lossy(&w))
        })();
        CloseHandle(h);
        r
    }
}

/// Reduce a command line to program and script names only. Arguments (which can hold secrets) are dropped.
fn script_names(cl: &str) -> String {
    let mut toks: Vec<String> = Vec::new();
    let (mut cur, mut inq) = (String::new(), false);
    for c in cl.chars() {
        match c {
            '"' => inq = !inq,
            ' ' if !inq => { if !cur.is_empty() { toks.push(std::mem::take(&mut cur)); } }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() { toks.push(cur); }
    let base = |t: &str| t.rsplit(|c| c == '\\' || c == '/').next().unwrap_or(t).to_string();
    let exts = [".sh", ".ps1", ".py", ".bat", ".cmd", ".js", ".vbs", ".exe"];
    let mut out: Vec<String> = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        let l = t.to_lowercase();
        if i == 0 || exts.iter().any(|e| l.ends_with(e)) { out.push(base(t)); }
        if out.len() >= 4 { break; }
    }
    out.join(" ")
}

fn burst(buf: &mut Vec<u8>) -> String {
    let mut seen: HashSet<(u32, u64)> = HashSet::new();
    let mut info: HashMap<u32, (String, u32)> = HashMap::new(); // pid -> (name, parent pid)
    let mut made: HashMap<u32, HashMap<String, u32>> = HashMap::new(); // parent pid -> child name -> count
    for round in 0..25 {
        if let Some(ps) = read_procs(buf) {
            for p in &ps { info.insert(p.pid, (p.name.clone(), p.ppid)); }
            for p in &ps {
                if seen.insert((p.pid, p.created)) && round > 0 {
                    *made.entry(p.ppid).or_default().entry(p.name.clone()).or_insert(0) += 1;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let mut rows: Vec<(u32, u32)> = made.iter().map(|(p, m)| (*p, m.values().sum())).collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1));
    let mut parts = Vec::new();
    for (pid, n) in rows.iter().take(3) {
        let (name, pp) = info.get(pid).cloned().unwrap_or_else(|| (format!("pid{}", pid), 0));
        let up = info.get(&pp).map(|x| x.0.clone()).unwrap_or_default();
        let mut kids: Vec<(&String, &u32)> = made[pid].iter().collect();
        kids.sort_by(|a, b| b.1.cmp(a.1));
        let kids = kids.iter().take(3).map(|(k, c)| format!("{} x{}", k, c)).collect::<Vec<_>>().join(", ");
        let cl = cmdline(*pid).map(|c| script_names(&c)).unwrap_or_default();
        parts.push(format!("{}#{}{}{} made {} processes in 5 s ({}){}", name, pid,
            if up.is_empty() { String::new() } else { format!(" (started by {})", up) }, "", n, kids,
            if cl.is_empty() { String::new() } else { format!(", running: {}", cl) }));
    }
    if parts.is_empty() { "burst watch saw no spawners (processes live under 200 ms; check Task Scheduler jobs and services)".into() } else { format!("Spawn burst watch: {}.", parts.join("; ")) }
}

fn now_unix() -> f64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0) }

fn paused_until(dir: &std::path::Path) -> f64 {
    let u = fs::read_to_string(dir.join("mode.json")).ok().and_then(|s| s.split(':').nth(1).and_then(|v| v.trim_matches(|c: char| !c.is_ascii_digit()).parse::<f64>().ok())).unwrap_or(0.0);
    if u > now_unix() { u } else { 0.0 }
}

/// Where field reports go (ferryvps route to grouchly n8n, mailed to helpmeagent); field-report-url.txt in the data
/// folder overrides it.
const REPORT_URL: &str = "https://reports.fu.observer/webhook/snifrig-report";

/// `snifrig send-report [--yes]`: show this PC's field report (made by `snifrig-fix field-report`),
/// what it is for and whether it is worth sending; send it only with --yes (the app's "Send it"
/// button). Nothing is sent on its own, ever.
fn send_report(dir: &std::path::Path, yes: bool) {
    let Ok(body) = fs::read_to_string(dir.join("field-report.json")) else {
        println!("No field report yet. Make one with: snifrig-fix field-report");
        return;
    };
    let body = body.trim().to_string();
    println!("What it is for: it tells us which of snifrig's checks work on this kind of PC and which do not, so we can make them work on every setup (a drive snifrig cannot read, a Windows build or a network card it has not seen). It holds no names, files, serial numbers or addresses.\n");
    println!("{}\n", body);
    let useful = body.contains("\"useful\":true");
    let why = json_str(&body, "why").unwrap_or_default();
    println!("{} {}\n", if useful { "Worth sending:" } else { "No need to send it:" }, why);
    if !yes { println!("To send it: snifrig send-report --yes"); return; }
    let url = fs::read_to_string(dir.join("field-report-url.txt")).ok().map(|s| s.trim().to_string()).filter(|s| s.starts_with("http")).unwrap_or_else(|| REPORT_URL.to_string());
    if url.is_empty() { println!("Not sent: no destination is set up yet. The report stays in {}.", dir.join("field-report.json").display()); return; }
    if post_json(&url, &body) {
        let _ = fs::write(dir.join("field-report-sent.txt"), format!("{:.0}\n", now_unix()));
        println!("Sent. Thank you.");
    } else {
        println!("Could not send it (no connection?). It stays in {}; try again later.", dir.join("field-report.json").display());
    }
}

fn post_json(url: &str, body: &str) -> bool {
    use windows_sys::Win32::Networking::WinHttp::*;
    let (https, rest) = match url.strip_prefix("https://") { Some(r) => (true, r), None => (false, url.strip_prefix("http://").unwrap_or(url)) };
    let (hp, path) = rest.split_once('/').map(|(h, p)| (h, format!("/{}", p))).unwrap_or((rest, "/".into()));
    let (host, port) = match hp.rsplit_once(':') { Some((h, p)) => (h, p.parse::<u16>().unwrap_or(if https { 443 } else { 80 })), None => (hp, if https { 443 } else { 80 }) };
    let w = |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
    let mut ok = false;
    unsafe {
        let s = WinHttpOpen(w("snifrig").as_ptr(), WINHTTP_ACCESS_TYPE_NO_PROXY, std::ptr::null(), std::ptr::null(), 0);
        if s.is_null() { return false; }
        WinHttpSetTimeouts(s, 5000, 5000, 5000, 5000);
        let c = WinHttpConnect(s, w(host).as_ptr(), port, 0);
        if !c.is_null() {
            let r = WinHttpOpenRequest(c, w("POST").as_ptr(), w(&path).as_ptr(), std::ptr::null(), std::ptr::null(), std::ptr::null(), if https { WINHTTP_FLAG_SECURE } else { 0 });
            if !r.is_null() {
                let h = w("Content-Type: application/json");
                if WinHttpSendRequest(r, h.as_ptr(), u32::MAX, body.as_ptr() as *const _, body.len() as u32, body.len() as u32, 0) != 0 && WinHttpReceiveResponse(r, std::ptr::null_mut()) != 0 { ok = true; }
                WinHttpCloseHandle(r);
            }
            WinHttpCloseHandle(c);
        }
        WinHttpCloseHandle(s);
    }
    ok
}
// ---- on-demand snapshot for the tray flyout: who is using CPU, RAM, GPU and VRAM right now ----
fn pdh_array(q: isize, path: &str, collect: bool) -> Vec<(String, f64)> {
    use windows_sys::Win32::System::Performance::*;
    let _ = collect;
    let mut out = Vec::new();
    unsafe {
        let w: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
        let mut c: isize = 0;
        if PdhAddEnglishCounterW(q, w.as_ptr(), 0, &mut c) != 0 { return out; }
        PdhCollectQueryData(q);
        std::thread::sleep(Duration::from_millis(1000));
        PdhCollectQueryData(q);
        let (mut sz, mut n) = (0u32, 0u32);
        PdhGetFormattedCounterArrayW(c, PDH_FMT_DOUBLE | 0x0000_8000, &mut sz, &mut n, std::ptr::null_mut());
        if sz == 0 { return out; }
        let mut b = vec![0u8; sz as usize + 64];
        let p = b.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W;
        if PdhGetFormattedCounterArrayW(c, PDH_FMT_DOUBLE | 0x0000_8000, &mut sz, &mut n, p) == 0 {
            for i in 0..n as usize {
                let it = &*p.add(i);
                let mut l = 0; while *it.szName.add(l) != 0 { l += 1; }
                let name = String::from_utf16_lossy(std::slice::from_raw_parts(it.szName, l));
                out.push((name, it.FmtValue.Anonymous.doubleValue));
            }
        }
    }
    out
}

fn pid_of(inst: &str) -> Option<u32> { inst.strip_prefix("pid_")?.split('_').next()?.parse().ok() }

fn top_json(mut v: Vec<(String, f64)>, dec: usize) -> String {
    v.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    v.iter().filter(|x| x.1 > 0.0).take(3).map(|(n, x)| format!("[\"{}\",{:.*}]", esc(n), dec, x)).collect::<Vec<_>>().join(",")
}

fn vram_total_mb() -> Option<f64> {
    use windows_sys::Win32::System::Registry::*;
    let mut best = 0u64;
    for i in 0..10 {
        let key: Vec<u16> = format!("SYSTEM\\CurrentControlSet\\Control\\Class\\{{4d36e968-e325-11ce-bfc1-08002be10318}}\\{:04}", i).encode_utf16().chain(Some(0)).collect();
        unsafe {
            let mut h: HKEY = std::ptr::null_mut();
            if RegOpenKeyExW(HKEY_LOCAL_MACHINE, key.as_ptr(), 0, KEY_READ, &mut h) != 0 { continue; }
            for name in ["HardwareInformation.qwMemorySize", "HardwareInformation.MemorySize"] {
                let n: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
                let (mut ty, mut v, mut sz) = (0u32, 0u64, 8u32);
                if RegQueryValueExW(h, n.as_ptr(), std::ptr::null(), &mut ty, &mut v as *mut u64 as *mut u8, &mut sz) == 0 && (ty == REG_QWORD || ty == REG_DWORD) {
                    let val = if ty == REG_DWORD { v & 0xFFFF_FFFF } else { v };
                    best = best.max(val);
                    if ty == REG_QWORD { break; }
                }
            }
            RegCloseKey(h);
        }
    }
    if best > 0 { Some(best as f64 / MB) } else { None }
}

pub fn snapshot(dir: &std::path::Path) {
    let mut buf = vec![0u8; 1 << 20];
    let a = read_procs(&mut buf).unwrap_or_default();
    let t0 = std::time::Instant::now();
    let q = unsafe { let mut q: isize = 0; if windows_sys::Win32::System::Performance::PdhOpenQueryW(std::ptr::null(), 0, &mut q) != 0 { 0 } else { q } };
    // GPU counters take ~1 s between samples, which doubles as the CPU sample window.
    let mut gpu_json = String::new();
    if q != 0 {
        let eng = pdh_array(q, "\\GPU Engine(*)\\Utilization Percentage", true);
        let mem = pdh_array(q, "\\GPU Process Memory(*)\\Dedicated Usage", false);
        let adp = pdh_array(q, "\\GPU Adapter Memory(*)\\Dedicated Usage", false);
        let b = read_procs(&mut buf).unwrap_or_default();
        let names: HashMap<u32, String> = b.iter().map(|p| (p.pid, p.name.clone())).collect();
        let nm = |pid: u32| names.get(&pid).cloned().unwrap_or_else(|| format!("pid {}", pid));
        let mut per: HashMap<(u32, String), f64> = HashMap::new();
        let mut kind: HashMap<String, f64> = HashMap::new();
        for (inst, v) in &eng {
            if let (Some(pid), Some(k)) = (pid_of(inst), inst.rsplit("engtype_").next()) {
                *per.entry((pid, k.to_string())).or_insert(0.0) += v;
                *kind.entry(k.to_string()).or_insert(0.0) += v;
            }
        }
        let mut best: HashMap<u32, f64> = HashMap::new();
        for ((pid, _), v) in &per { let e = best.entry(*pid).or_insert(0.0); if *v > *e { *e = *v; } }
        let util = kind.values().cloned().fold(0.0f64, f64::max).min(100.0);
        let gtop = top_json(best.iter().map(|(p, v)| (nm(*p), *v)).collect(), 0);
        let mut vm: HashMap<u32, f64> = HashMap::new();
        for (inst, v) in &mem { if let Some(pid) = pid_of(inst) { *vm.entry(pid).or_insert(0.0) += v / MB; } }
        let vtop = top_json(vm.iter().map(|(p, v)| (nm(*p), *v)).collect(), 0);
        let vused: f64 = adp.iter().map(|x| x.1).sum::<f64>() / MB;
        let vt = vram_total_mb().map(|t| format!(",\"total_mb\":{:.0}", t)).unwrap_or_default();
        if !eng.is_empty() || !mem.is_empty() {
            gpu_json = format!(",\"gpu\":{{\"util\":{:.0},\"top\":[{}]}},\"vram\":{{\"used_mb\":{:.0}{},\"top\":[{}]}}", util, gtop, vused, vt, vtop);
        }
        unsafe { windows_sys::Win32::System::Performance::PdhCloseQuery(q); }
        let secs = t0.elapsed().as_secs_f64().max(0.5);
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) as f64;
        let before: HashMap<u32, u64> = a.iter().map(|p| (p.pid, p.cpu)).collect();
        let mut cpu: Vec<(String, f64)> = Vec::new();
        let mut total = 0.0;
        for p in &b {
            if p.pid == 0 { continue; }
            if let Some(&c0) = before.get(&p.pid) {
                let pct = p.cpu.saturating_sub(c0) as f64 / 1e7 / secs / cores * 100.0;
                total += pct;
                cpu.push((p.name.clone(), pct));
            }
        }
        let mut agg: HashMap<String, f64> = HashMap::new();
        for (n, v) in cpu { *agg.entry(n).or_insert(0.0) += v; }
        let mut ram: HashMap<String, f64> = HashMap::new();
        for p in &b { *ram.entry(p.name.clone()).or_insert(0.0) += mb(p.private); }
        let g = read_glob();
        let line = format!("{{\"unix\":{:.0},\"cpu\":{{\"total\":{:.0},\"top\":[{}]}},\"ram\":{{\"used_mb\":{:.0},\"total_mb\":{:.0},\"top\":[{}]}}{}}}",
            now_unix(), total.min(100.0), top_json(agg.into_iter().collect(), 0), g.total_mb - g.avail_mb, g.total_mb, top_json(ram.into_iter().collect(), 0), gpu_json);
        let _ = fs::write(dir.join("snapshot.json"), &line);
        println!("{}", line);
    }
}
#[cfg(test)]
mod tests;
