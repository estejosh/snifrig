//! FULL STOP: one click (tray top item, or Ctrl+Alt+Pause) suspends the process trees of every heavy
//! job Ferryman has granted, so CPU and GPU work stops at once. A second click, or the time set, lets
//! them go on. Suspend, never kill (ADR 0033). Works without the fixer licence; opens no window and
//! takes no focus.
//!
//! Roots: the `pid` of each grants.jsonl line and of each live `.run` queue ticket. A granted job is its
//! root plus every process it started (a new child of a suspended tree is caught by the next sweep,
//! once a second while the stop is on).
//!
//! State: `<data dir>/fullstop.json` = {"since","until" (0 = until released),"free_gpu","pids"} while on.
//! `pids` are the processes this stop suspended, so release (or a tray restart) resumes exactly those.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

const FILE: &str = "fullstop.json";

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Stop { pub since: f64, pub until: f64, pub free_gpu: bool, pub pids: Vec<u32> }

impl Stop {
    /// In force at `t`: no end set (until = 0), or the end not reached yet.
    pub fn active(&self, t: f64) -> bool { self.until == 0.0 || t < self.until }
}

fn now() -> f64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0) }

fn parse(t: &str) -> Option<Stop> {
    let pids = t.split("\"pids\":[").nth(1).and_then(|r| r.split(']').next()).unwrap_or("")
        .split(',').filter_map(|p| p.trim().parse().ok()).collect();
    Some(Stop { since: crate::machinestate::field(t, "since")?, until: crate::machinestate::field(t, "until").unwrap_or(0.0),
        free_gpu: t.contains("\"free_gpu\":true"), pids })
}

fn render(s: &Stop) -> String {
    let pids = s.pids.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(",");
    format!("{{\"since\":{:.0},\"until\":{:.0},\"free_gpu\":{},\"pids\":[{}]}}", s.since, s.until, s.free_gpu, pids)
}

/// The stop on disk, if one is set (whether or not its time is up; `active` decides).
pub fn read(dir: &Path) -> Option<Stop> { parse(&std::fs::read_to_string(dir.join(FILE)).ok()?) }

fn write(dir: &Path, s: &Stop) { let _ = crate::machinestate::atomic_write(&dir.join(FILE), &render(s)); }

/// Turn FULL STOP on now. `until` = 0 lasts until released. Suspends the granted trees at once.
pub fn on(dir: &Path, until: f64, free_gpu: bool) -> Option<Stop> {
    write(dir, &Stop { since: now(), until, free_gpu, pids: Vec::new() });
    sweep(dir)
}

/// Keep the stop in force: suspend every granted tree not yet suspended (a job that started during
/// the stop). Releases by itself when its time is up. Returns the stop while it is on.
pub fn sweep(dir: &Path) -> Option<Stop> {
    let mut s = read(dir)?;
    if !s.active(now()) { release(dir); return None; }
    let procs = sys::processes();
    let pairs: Vec<(u32, u32)> = procs.iter().map(|p| (p.0, p.1)).collect();
    let mut changed = false;
    for pid in tree(&roots(dir), &pairs, std::process::id()) {
        if !s.pids.contains(&pid) && sys::set(pid, true) { s.pids.push(pid); changed = true; }
    }
    if changed { write(dir, &s); }
    Some(s)
}

/// Let go: resume every process this stop suspended, then forget the stop.
pub fn release(dir: &Path) {
    if let Some(s) = read(dir) { for &pid in &s.pids { sys::set(pid, false); } }
    let _ = std::fs::remove_file(dir.join(FILE));
}

/// The pids Ferryman granted here: grants.jsonl `"pid"` lines and live `.run` tickets (first field).
pub fn roots(dir: &Path) -> Vec<u32> {
    let mut v: Vec<u32> = std::fs::read_to_string(dir.join("grants.jsonl")).unwrap_or_default().lines()
        .filter_map(|l| crate::machinestate::field(l, "pid")).map(|p| p as u32).collect();
    if let Ok(d) = std::fs::read_dir(dir.join("queue")) {
        for e in d.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("run") { continue; }
            if let Some(pid) = std::fs::read_to_string(&p).ok().and_then(|t| t.split('\t').next()?.trim().parse::<u32>().ok()) { v.push(pid); }
        }
    }
    v.retain(|&p| p > 4);
    v.sort();
    v.dedup();
    v
}

/// Every process under `roots` (the roots included), from (pid, parent pid) pairs. Never pid 0 or 4
/// (the system) and never `me`. Pure.
pub fn tree(roots: &[u32], procs: &[(u32, u32)], me: u32) -> Vec<u32> {
    let mut out: Vec<u32> = Vec::new();
    let mut todo: Vec<u32> = roots.to_vec();
    while let Some(p) = todo.pop() {
        if p <= 4 || p == me || out.contains(&p) { continue; }
        out.push(p);
        todo.extend(procs.iter().filter(|(_, parent)| *parent == p).map(|(c, _)| *c));
    }
    out.sort();
    out
}

/// The foreground window's (exe name in lower case, title). Empty when there is none.
pub fn foreground() -> (String, String) { sys::foreground() }

/// Running processes, (pid, parent pid, exe name in lower case).
pub fn processes() -> Vec<(u32, u32, String)> { sys::processes() }

/// `snifrig full-stop on [--hours N] [--free-gpu]`, `full-stop off`, `full-stop status`. None for other args.
pub fn cli(args: &[String]) -> Option<i32> {
    if args.first().map(String::as_str) != Some("full-stop") { return None; }
    let rest = &args[1..];
    let dir = rest.iter().position(|a| a == "--dir").and_then(|i| rest.get(i + 1)).map(std::path::PathBuf::from).unwrap_or_else(crate::default_dir);
    let hours = rest.iter().position(|a| a == "--hours").and_then(|i| rest.get(i + 1)).and_then(|v| v.parse::<f64>().ok());
    Some(match rest.first().map(String::as_str) {
        Some("on") => {
            let until = hours.map_or(0.0, |h| now() + h * 3600.0);
            let n = on(&dir, until, rest.iter().any(|a| a == "--free-gpu")).map_or(0, |s| s.pids.len());
            println!("FULL STOP on: {} granted process{} suspended", n, if n == 1 { "" } else { "es" });
            0
        }
        Some("off") => { release(&dir); println!("FULL STOP off"); 0 }
        _ => { println!("{}", if sweep(&dir).is_some() { "FULL STOP is on" } else { "FULL STOP is off" }); 0 }
    })
}

#[cfg(windows)]
mod sys {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS};
    use windows_sys::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SUSPEND_RESUME};
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId};

    // The same calls Process Explorer's suspend uses; ntdll exports them without a header we need.
    #[link(name = "ntdll", kind = "raw-dylib")]
    extern "system" {
        fn NtSuspendProcess(h: HANDLE) -> i32;
        fn NtResumeProcess(h: HANDLE) -> i32;
    }

    /// Suspend (true) or resume (false) every thread of a process. False when it cannot be opened
    /// (gone, or protected).
    pub fn set(pid: u32, suspend: bool) -> bool {
        unsafe {
            let h = OpenProcess(PROCESS_SUSPEND_RESUME, 0, pid);
            if h.is_null() { return false; }
            let st = if suspend { NtSuspendProcess(h) } else { NtResumeProcess(h) };
            CloseHandle(h);
            st >= 0
        }
    }

    pub fn processes() -> Vec<(u32, u32, String)> {
        let mut v = Vec::new();
        unsafe {
            let h = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if h == INVALID_HANDLE_VALUE { return v; }
            let mut e: PROCESSENTRY32W = std::mem::zeroed();
            e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            if Process32FirstW(h, &mut e) != 0 {
                loop {
                    let end = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
                    v.push((e.th32ProcessID, e.th32ParentProcessID, String::from_utf16_lossy(&e.szExeFile[..end]).to_lowercase()));
                    if Process32NextW(h, &mut e) == 0 { break; }
                }
            }
            CloseHandle(h);
        }
        v
    }

    pub fn foreground() -> (String, String) {
        unsafe {
            let w = GetForegroundWindow();
            if w.is_null() { return (String::new(), String::new()); }
            let mut t = [0u16; 512];
            let n = GetWindowTextW(w, t.as_mut_ptr(), t.len() as i32).max(0) as usize;
            let title = String::from_utf16_lossy(&t[..n]);
            let mut pid = 0u32;
            GetWindowThreadProcessId(w, &mut pid);
            let mut exe = String::new();
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if !h.is_null() {
                let mut b = [0u16; 512];
                let mut len = b.len() as u32;
                if QueryFullProcessImageNameW(h, 0, b.as_mut_ptr(), &mut len) != 0 {
                    exe = String::from_utf16_lossy(&b[..len as usize]).rsplit('\\').next().unwrap_or("").to_lowercase();
                }
                CloseHandle(h);
            }
            (exe, title)
        }
    }
}

#[cfg(not(windows))]
mod sys {
    /// SIGSTOP (true) or SIGCONT (false). False when the process is gone.
    pub fn set(pid: u32, suspend: bool) -> bool {
        unsafe { libc::kill(pid as libc::pid_t, if suspend { libc::SIGSTOP } else { libc::SIGCONT }) == 0 }
    }

    /// From /proc: "pid (comm) state ppid ...". The comm may hold spaces, so split after the last ')'.
    pub fn processes() -> Vec<(u32, u32, String)> {
        std::fs::read_dir("/proc").map(|d| d.flatten().filter_map(|e| {
            let pid: u32 = e.file_name().to_str()?.parse().ok()?;
            let st = std::fs::read_to_string(e.path().join("stat")).ok()?;
            let (head, rest) = st.rsplit_once(')')?;
            let ppid: u32 = rest.split_whitespace().nth(1)?.parse().ok()?;
            let comm = head.split_once('(')?.1.to_lowercase();
            Some((pid, ppid, comm))
        }).collect()).unwrap_or_default()
    }

    pub fn foreground() -> (String, String) { (String::new(), String::new()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_takes_descendants_and_skips_system_and_self() {
        // 10 -> 11 -> 12; 20 unrelated; 4 is the system; 99 is us
        let procs = [(10, 1), (11, 10), (12, 11), (20, 1), (99, 10)];
        assert_eq!(tree(&[10], &procs, 99), vec![10, 11, 12]);
        assert_eq!(tree(&[4, 20], &procs, 99), vec![20]);
        assert_eq!(tree(&[11], &procs, 0), vec![11, 12]); // 99 is under 10, not 11
        // a cycle in the table does not loop forever
        assert_eq!(tree(&[10], &[(10, 11), (11, 10)], 0), vec![10, 11]);
    }

    #[test]
    fn stop_round_trips_and_expires() {
        let s = Stop { since: 100.0, until: 3700.0, free_gpu: true, pids: vec![12, 40] };
        assert_eq!(parse(&render(&s)), Some(s.clone()));
        assert!(s.active(3699.0) && !s.active(3700.0));
        let open = Stop { until: 0.0, ..s };
        assert!(open.active(1e12), "no end set: on until released");
    }

    fn spin_child_env(file: &Path, grand: bool) -> std::process::Child {
        let mut c = std::process::Command::new(std::env::current_exe().unwrap());
        c.args(["--exact", "fullstop::tests::spin_child", "--nocapture", "--test-threads=1"])
            .env("SNIFRIG_FS_SPIN", file)
            .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        if grand { c.env("SNIFRIG_FS_GRAND", "1"); } else { c.env_remove("SNIFRIG_FS_GRAND"); } // no endless chain
        c.spawn().unwrap()
    }

    fn lines(p: &Path) -> usize { std::fs::read_to_string(p).map_or(0, |t| t.lines().count()) }

    /// The real thing: a parent that writes every 50 ms and a grandchild doing the same. FULL STOP
    /// freezes both (the files stop growing), release lets both carry on.
    #[test]
    fn full_stop_suspends_and_resumes_a_real_process_tree() {
        if std::env::var("SNIFRIG_FS_SPIN").is_ok() { return; } // only the spawned child runs spin_child
        let d = std::env::temp_dir().join(format!("snifrig-fs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let (f, g) = (d.join("parent.txt"), d.join("grand.txt"));
        let mut child = spin_child_env(&f, true);
        let wait = |p: &Path, n: usize| { for _ in 0..400 { if lines(p) >= n { return true; } std::thread::sleep(std::time::Duration::from_millis(25)); } false };
        assert!(wait(&f, 3) && wait(&g, 3), "tree did not start");
        std::fs::write(d.join("grants.jsonl"), format!("{{\"pid\":{},\"name\":\"spin\"}}\n", child.id())).unwrap();

        let s = on(&d, 0.0, false).expect("stop is on");
        assert!(s.pids.len() >= 2, "parent and grandchild suspended: {:?}", s.pids);
        std::thread::sleep(std::time::Duration::from_millis(300));
        let (a, b) = (lines(&f), lines(&g));
        std::thread::sleep(std::time::Duration::from_millis(1000));
        assert_eq!((lines(&f), lines(&g)), (a, b), "frozen while FULL STOP is on");

        release(&d);
        assert!(wait(&f, a + 5) && wait(&g, b + 5), "both run again after release");
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Child side of the test above. Does nothing unless the parent set SNIFRIG_FS_SPIN.
    #[test]
    fn spin_child() {
        let Ok(file) = std::env::var("SNIFRIG_FS_SPIN") else { return };
        let mut grand = None;
        if std::env::var("SNIFRIG_FS_GRAND").is_ok() {
            let g = std::path::PathBuf::from(&file).with_file_name("grand.txt");
            grand = Some(spin_child_env(&g, false));
        }
        for _ in 0..2400 { // 2 min at most, then give up
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&file) { let _ = writeln!(f, "x"); }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        if let Some(mut g) = grand { let _ = g.kill(); }
    }
}
