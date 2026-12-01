//! Enforces what Ferryman grants, and names what slows the machine.
//!
//! Fleet jobs: `grants.jsonl` (written by Ferryman from `ferry machine status`) lists what each job
//! may use. A granted process tree that goes over its grant while the machine is slowing is capped
//! (CPU rate limit, working-set limit: Windows job objects on beastly, cgroups on grouchly). It slows,
//! it is never killed. A heavy process with no grant is flagged to Ferryman once and held to the
//! background share while the machine is slowing. Caps are lifted when the slowdown has passed.
//! Josh's reserve (25% CPU, 16 GB by default) is taken off the top before any grant counts.
//!
//! Josh's own apps: when the machine slows, the app causing it is named in one notice. Only if it is
//! in the background, not a game, and the cause, its priority is lowered (reversible). Never a
//! memory cap, never closed.
//!
//! grants.jsonl, one flat object per line:
//!   {"reserve_cpu_pct":25,"reserve_mem_mb":16384}
//!   {"name":"cargo.exe","pid":1234,"cpu_pct":30,"mem_mb":8192}   (pid optional: every process by that name;
//!                                                                  cpu_pct is a share of the whole machine)
use crate::json::{num_field, str_field};
use crate::sys::Proc;
use std::collections::{HashMap, HashSet};
use std::path::Path;

pub const FILE: &str = "grants.jsonl";
pub const LOG: &str = "enforce.log";
/// Share of the machine a heavy process without a grant is held to.
pub const BACKGROUND_PCT: f64 = 10.0;
/// A process without a grant is heavy at this share of the machine, or this much memory.
const HEAVY_CPU_PCT: f64 = 25.0;
const HEAVY_MEM_MB: f64 = 6144.0;
/// A grant is exceeded only past this much slack (CPU readings wobble).
const SLACK: f64 = 1.1;
/// Ticks in a row before anything is capped or flagged.
const STREAK: u32 = 2;
/// Seconds of calm, and of holding a cap, before it is lifted.
const CALM_SECS: f64 = 20.0;
/// An app of Josh's is only a cause when it uses this much.
const APP_CPU_PCT: f64 = 20.0;
const APP_MEM_MB: f64 = 4096.0;
const APP_NOTICE_SECS: f64 = 3600.0;

#[derive(Clone, Debug, PartialEq)]
pub struct Grant { pub name: String, pub pid: u32, pub cpu_pct: f64, pub mem_mb: f64 }

#[derive(Clone, Debug, PartialEq)]
pub struct Grants { pub reserve_cpu_pct: f64, pub reserve_mem_mb: f64, pub list: Vec<Grant>,
    /// grants.jsonl exists: Ferryman is granting on this machine. Without it nothing is "ungranted".
    pub present: bool }

impl Default for Grants { fn default() -> Self { Grants { reserve_cpu_pct: 25.0, reserve_mem_mb: 16384.0, list: Vec::new(), present: false } } }

pub fn parse(text: &str) -> Grants {
    let mut g = Grants { present: true, ..Grants::default() };
    for l in text.lines().map(str::trim).filter(|l| l.starts_with('{')) {
        if let Some(v) = num_field(l, "reserve_cpu_pct") { g.reserve_cpu_pct = v.clamp(0.0, 100.0); }
        if let Some(v) = num_field(l, "reserve_mem_mb") { g.reserve_mem_mb = v.max(0.0); }
        let (name, pid) = (str_field(l, "name").unwrap_or_default(), num_field(l, "pid").unwrap_or(0.0) as u32);
        if name.is_empty() && pid == 0 { continue; }
        g.list.push(Grant { name, pid, cpu_pct: num_field(l, "cpu_pct").unwrap_or(0.0), mem_mb: num_field(l, "mem_mb").unwrap_or(0.0) });
    }
    g
}

pub fn load(dir: &Path) -> Grants { std::fs::read_to_string(dir.join(FILE)).map(|t| parse(&t)).unwrap_or_default() }

impl Grants {
    /// Josh's reserve is never handed out: grants share what is left, in order, whatever they ask.
    pub fn clamp(&mut self, total_mb: f64) {
        let (mut cpu, mut mem) = ((100.0 - self.reserve_cpu_pct).max(1.0), (total_mb - self.reserve_mem_mb).max(256.0));
        for g in &mut self.list {
            if g.cpu_pct > 0.0 { g.cpu_pct = g.cpu_pct.min(cpu).max(1.0); cpu = (cpu - g.cpu_pct).max(1.0); }
            if g.mem_mb > 0.0 { g.mem_mb = g.mem_mb.min(mem).max(256.0); mem = (mem - g.mem_mb).max(256.0); }
        }
    }
}

/// What the machine feels like right now. `Some(reason)` when it is slowing.
#[derive(Clone, Debug, Default)]
pub struct Pressure { pub lag: bool, pub cpu_pct: f64, pub avail_mb: f64, pub commit_pct: f64 }

impl Pressure {
    pub fn slowing(&self) -> Option<String> {
        if self.lag { Some("input is lagging".into()) }
        else if self.cpu_pct >= 90.0 { Some(format!("the CPU is {:.0}% busy", self.cpu_pct)) }
        else if self.avail_mb > 0.0 && self.avail_mb < 4096.0 { Some(format!("only {:.1} GB of memory is free", self.avail_mb / 1024.0)) }
        else if self.commit_pct >= 90.0 { Some(format!("memory is {:.0}% committed", self.commit_pct)) }
        else { None }
    }
}

/// The OS calls, so tests can run without touching a real process.
pub trait Os {
    fn cap(&mut self, pid: u32, cpu_pct: Option<f64>, mem_mb: Option<f64>) -> Result<(), String>;
    fn lift(&mut self, pid: u32);
    fn priority(&mut self, pid: u32) -> Option<u32>;
    fn set_priority(&mut self, pid: u32, class: u32) -> Result<(), String>;
}

pub struct SysOs;
impl Os for SysOs {
    fn cap(&mut self, pid: u32, cpu: Option<f64>, mem: Option<f64>) -> Result<(), String> {
        if let Some(c) = cpu { crate::sys::cap_cpu(pid, c.round().max(1.0) as u32)?; }
        if let Some(m) = mem { crate::sys::cap_mem(pid, m)?; }
        Ok(())
    }
    fn lift(&mut self, pid: u32) { let _ = crate::sys::uncap(pid); let _ = crate::sys::uncap_mem(pid); }
    fn priority(&mut self, pid: u32) -> Option<u32> { crate::sys::get_priority(pid) }
    fn set_priority(&mut self, pid: u32, class: u32) -> Result<(), String> { crate::sys::set_priority(pid, class) }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind { Cap, Lift, Flag, AppNotice, AppEase, AppRestore }

/// One thing that happened. The caller logs it (`log`) and shows it; `Flag` also goes to Ferryman.
#[derive(Clone, Debug)]
pub struct Event { pub kind: Kind, pub msg: String }

pub struct In<'a> {
    pub now: f64,
    pub procs: &'a [Proc],
    /// Logical cores (100% of one core is `cores`-th of the machine).
    pub cores: f64,
    pub total_mb: f64,
    pub fg_pid: Option<u32>,
    /// Processes that own a window on screen: Josh's apps.
    pub windowed: &'a HashSet<u32>,
    /// A game is running or in front: Josh's apps are left alone.
    pub gaming: bool,
    pub is_game: &'a dyn Fn(&str) -> bool,
    pub is_protected: &'a dyn Fn(&str) -> bool,
    pub pressure: Option<String>,
    /// Peak mode (Josh is away for long): granted jobs run uncapped.
    pub peak: bool,
}

struct Capped { created: u64, name: String, label: String, since: f64 }
struct Eased { created: u64, name: String, orig: u32 }

#[derive(Default)]
pub struct Enforcer {
    prev: HashMap<u32, (u64, f64)>,
    capped: HashMap<u32, Capped>,
    eased: HashMap<u32, Eased>,
    streak: HashMap<String, u32>,
    flagged: HashSet<(u32, u64)>,
    app_said: HashMap<String, f64>,
    calm_since: Option<f64>,
}

fn pretty(name: &str) -> String {
    let n = name.trim_end_matches(".exe").trim_end_matches(".EXE");
    let mut c = n.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}
fn gb(mb: f64) -> String { format!("{:.1} GB", mb / 1024.0) }

impl Enforcer {
    pub fn tick(&mut self, os: &mut dyn Os, g: &Grants, i: &In) -> Vec<Event> {
        let mut ev = Vec::new();
        // CPU used by each process since the last tick, in % of one core.
        let mut use_pct: HashMap<u32, f64> = HashMap::new();
        for p in i.procs {
            if let Some(&(c0, t0)) = self.prev.get(&p.pid) {
                if i.now > t0 { use_pct.insert(p.pid, (p.cpu.saturating_sub(c0) as f64 / 1e7) / (i.now - t0) * 100.0); }
            }
        }
        self.prev = i.procs.iter().map(|p| (p.pid, (p.cpu, i.now))).collect();
        let by_pid: HashMap<u32, &Proc> = i.procs.iter().map(|p| (p.pid, p)).collect();
        let mut kids: HashMap<u32, Vec<u32>> = HashMap::new();
        for p in i.procs { if by_pid.get(&p.ppid).map_or(false, |par| par.created <= p.created) { kids.entry(p.ppid).or_default().push(p.pid); } }
        let tree = |roots: Vec<u32>| -> Vec<u32> {
            let mut out = roots; let mut k = 0;
            while k < out.len() { if let Some(c) = kids.get(&out[k]) { for &x in c { if !out.contains(&x) { out.push(x); } } } k += 1; }
            out
        };
        let machine = |pids: &[u32]| pids.iter().map(|p| use_pct.get(p).copied().unwrap_or(0.0)).sum::<f64>() / i.cores.max(1.0);
        let mem_of = |pids: &[u32]| pids.iter().filter_map(|p| by_pid.get(p)).map(|p| p.private as f64 / 1048576.0).sum::<f64>();

        // Capped processes that are gone are forgotten; the OS dropped their limits with them.
        self.capped.retain(|pid, c| by_pid.get(pid).map_or(false, |p| p.created == c.created));
        self.eased.retain(|pid, e| by_pid.get(pid).map_or(false, |p| p.created == e.created));

        let slowing = i.pressure.clone();
        let mut granted: HashSet<u32> = HashSet::new();
        // ---- fleet jobs with a grant ----
        for gr in &g.list {
            let roots: Vec<u32> = i.procs.iter().filter(|p| if gr.pid != 0 { p.pid == gr.pid } else { p.name.eq_ignore_ascii_case(&gr.name) }).map(|p| p.pid).collect();
            let pids = tree(roots);
            granted.extend(pids.iter().copied());
            if pids.is_empty() { continue; }
            if i.peak { for pid in &pids { if self.capped.remove(pid).is_some() { os.lift(*pid); } } continue; }
            let label = if gr.name.is_empty() { format!("pid {}", gr.pid) } else { gr.name.clone() };
            let (cpu, mem) = (machine(&pids), mem_of(&pids));
            let (over_cpu, over_mem) = (gr.cpu_pct > 0.0 && cpu > gr.cpu_pct * SLACK, gr.mem_mb > 0.0 && mem > gr.mem_mb * SLACK);
            let st = self.streak.entry(label.clone()).or_insert(0);
            if (over_cpu || over_mem) && slowing.is_some() { *st += 1; } else { *st = 0; }
            let already = pids.iter().any(|p| self.capped.get(p).map_or(false, |c| c.label == label));
            // While capped, keep every process of the tree under it (children start after the cap).
            if already || *self.streak.get(&label).unwrap_or(&0) >= STREAK {
                if !already && (over_cpu || over_mem) {
                    ev.push(Event { kind: Kind::Cap, msg: format!("capped {}: {}{}{}, granted {}{}; {}. It runs slower, nothing is closed.",
                        label,
                        if over_cpu { format!("using {:.0}% of the CPU", cpu) } else { String::new() },
                        if over_cpu && over_mem { " and " } else { "" },
                        if over_mem { format!("{} of memory", gb(mem)) } else { String::new() },
                        if gr.cpu_pct > 0.0 { format!("{:.0}%", gr.cpu_pct) } else { String::new() },
                        if gr.mem_mb > 0.0 { format!("{}{}", if gr.cpu_pct > 0.0 { " and " } else { "" }, gb(gr.mem_mb)) } else { String::new() },
                        slowing.clone().unwrap_or_default()) });
                }
                let cur_cpu_total: f64 = pids.iter().map(|p| use_pct.get(p).copied().unwrap_or(0.0)).sum::<f64>().max(0.001);
                let cur_mem_total = mem.max(1.0);
                for &pid in &pids {
                    let Some(p) = by_pid.get(&pid) else { continue };
                    if (i.is_protected)(&p.name) { continue; }
                    // The grant is for the whole tree: each process gets its share of it.
                    let cpu_cap = (gr.cpu_pct > 0.0 && (over_cpu || self.capped.contains_key(&pid) || already))
                        .then(|| (gr.cpu_pct * use_pct.get(&pid).copied().unwrap_or(0.0) / cur_cpu_total).max(1.0));
                    let mem_cap = (gr.mem_mb > 0.0 && (over_mem || already))
                        .then(|| (gr.mem_mb * (p.private as f64 / 1048576.0) / cur_mem_total).max(64.0));
                    if cpu_cap.is_none() && mem_cap.is_none() { continue; }
                    match os.cap(pid, cpu_cap, mem_cap) {
                        Ok(()) => { self.capped.entry(pid).or_insert(Capped { created: p.created, name: p.name.clone(), label: label.clone(), since: i.now }); }
                        Err(e) => { if !self.capped.contains_key(&pid) { ev.push(Event { kind: Kind::Cap, msg: format!("could not cap {} ({}): {}", label, p.name, e) }); self.capped.insert(pid, Capped { created: p.created, name: p.name.clone(), label: label.clone(), since: i.now }); } }
                    }
                }
            }
        }

        // ---- heavy processes without a grant ----
        let apps = self.app_groups(i, &by_pid, &use_pct, &granted);
        let app_pids: HashSet<u32> = apps.iter().flat_map(|a| a.pids.iter().copied()).collect();
        // Started by Josh: some parent up the chain owns a window (his terminal, his editor).
        let from_window = |p: &Proc| {
            let mut cur = p;
            for _ in 0..32 {
                let Some(par) = by_pid.get(&cur.ppid).copied().filter(|par| par.created <= cur.created && par.pid != cur.pid) else { return false };
                if i.windowed.contains(&par.pid) { return true; }
                cur = par;
            }
            false
        };
        for p in i.procs.iter().filter(|_| g.present) {
            if granted.contains(&p.pid) || app_pids.contains(&p.pid) || i.windowed.contains(&p.pid) || from_window(p) || (i.is_protected)(&p.name) || (i.is_game)(&p.name) || crate::crashguard::is_wsl(&p.name) { continue; }
            let (cpu, mem) = (machine(&[p.pid]), p.private as f64 / 1048576.0);
            let key = format!("heavy:{}:{}", p.pid, p.created);
            if cpu < HEAVY_CPU_PCT && mem < HEAVY_MEM_MB { self.streak.remove(&key); continue; }
            let st = self.streak.entry(key).or_insert(0);
            *st += 1;
            if *st < STREAK + 1 { continue; }
            if self.flagged.insert((p.pid, p.created)) {
                ev.push(Event { kind: Kind::Flag, msg: format!("{} (pid {}) is using {:.0}% of the CPU and {} of memory and has no grant from Ferryman", p.name, p.pid, cpu, gb(mem)) });
            }
            if let (Some(why), true) = (&slowing, cpu >= HEAVY_CPU_PCT && !self.capped.contains_key(&p.pid)) {
                match os.cap(p.pid, Some(BACKGROUND_PCT), None) {
                    Ok(()) => { self.capped.insert(p.pid, Capped { created: p.created, name: p.name.clone(), label: "no grant".into(), since: i.now });
                        ev.push(Event { kind: Kind::Cap, msg: format!("capped {} (pid {}, no grant) to the background share of {:.0}% of the CPU: {}", p.name, p.pid, BACKGROUND_PCT, why) }); }
                    Err(e) => { self.capped.insert(p.pid, Capped { created: p.created, name: p.name.clone(), label: "no grant".into(), since: i.now }); ev.push(Event { kind: Kind::Cap, msg: format!("could not cap {} (pid {}): {}", p.name, p.pid, e) }); }
                }
            }
        }

        // ---- Josh's apps ----
        if let Some(why) = &slowing {
            if !i.gaming {
                let cause = apps.iter().filter(|a| a.cpu >= APP_CPU_PCT || a.mb >= APP_MEM_MB)
                    .max_by(|a, b| (a.cpu / 100.0).max(a.mb / i.total_mb.max(1.0)).partial_cmp(&(b.cpu / 100.0).max(b.mb / i.total_mb.max(1.0))).unwrap_or(std::cmp::Ordering::Equal));
                if let Some(a) = cause {
                    if (i.is_game)(&a.name) { /* never touch a game */ }
                    else {
                        if self.app_said.get(&a.name).map_or(true, |t| i.now - t >= APP_NOTICE_SECS) {
                            self.app_said.insert(a.name.clone(), i.now);
                            let mut use_s = Vec::new();
                            if a.mb >= APP_MEM_MB { use_s.push(format!("{} of memory", gb(a.mb))); }
                            if a.cpu >= APP_CPU_PCT { use_s.push(format!("{:.0}% of the CPU", a.cpu)); }
                            ev.push(Event { kind: Kind::AppNotice, msg: format!("{} is using {}, and the PC is slowing ({}).", pretty(&a.name), use_s.join(" and "), why) });
                        }
                        let in_front = i.fg_pid.map_or(false, |f| a.pids.contains(&f));
                        if !in_front && !(i.is_protected)(&a.name) {
                            let mut done = 0;
                            for &pid in &a.pids {
                                let Some(p) = by_pid.get(&pid) else { continue };
                                if self.eased.contains_key(&pid) { continue; }
                                if let Some(cl) = os.priority(pid).filter(|&c| c == crate::sys::NORMAL) {
                                    if os.set_priority(pid, crate::sys::BELOW_NORMAL).is_ok() { self.eased.insert(pid, Eased { created: p.created, name: p.name.clone(), orig: cl }); done += 1; }
                                }
                            }
                            if done > 0 { ev.push(Event { kind: Kind::AppEase, msg: format!("lowered {} to below-normal priority ({} process{}): it is in the background and is what is slowing the PC. It goes back when the slowdown ends or when you switch to it.", pretty(&a.name), done, if done == 1 { "" } else { "es" }) }); }
                        }
                    }
                }
            }
        }
        // An eased app comes back when it is in front again, or a game starts.
        let front: Vec<u32> = self.eased.keys().copied().filter(|p| i.gaming || i.fg_pid.map_or(false, |f| f == *p || by_pid.get(&f).zip(by_pid.get(p)).map_or(false, |(a, b)| a.name == b.name))).collect();
        self.restore(os, &front, "you switched to it", &mut ev);

        // ---- lift when the pressure is gone ----
        if slowing.is_some() { self.calm_since = None; }
        else {
            let since = *self.calm_since.get_or_insert(i.now);
            if i.now - since >= CALM_SECS {
                let done: Vec<u32> = self.capped.iter().filter(|(_, c)| i.now - c.since >= CALM_SECS).map(|(p, _)| *p).collect();
                let mut by_label: Vec<(String, Vec<String>)> = Vec::new();
                for pid in done {
                    let c = self.capped.remove(&pid).unwrap();
                    os.lift(pid);
                    match by_label.iter_mut().find(|(l, _)| *l == c.label) { Some((_, v)) => v.push(c.name), None => by_label.push((c.label, vec![c.name])) }
                }
                for (l, n) in by_label { ev.push(Event { kind: Kind::Lift, msg: format!("lifted the cap on {} ({} process{}): the slowdown is over", l, n.len(), if n.len() == 1 { "" } else { "es" }) }); }
                let all: Vec<u32> = self.eased.keys().copied().collect();
                self.restore(os, &all, "the slowdown is over", &mut ev);
                self.streak.retain(|k, _| k.starts_with("heavy:"));
            }
        }
        ev
    }

    fn restore(&mut self, os: &mut dyn Os, pids: &[u32], why: &str, ev: &mut Vec<Event>) {
        let mut names: Vec<String> = Vec::new();
        for pid in pids { if let Some(e) = self.eased.remove(pid) { let _ = os.set_priority(*pid, e.orig); if !names.contains(&e.name) { names.push(e.name); } } }
        for n in names { ev.push(Event { kind: Kind::AppRestore, msg: format!("{} is back at normal priority: {}", pretty(&n), why) }); }
    }

    /// Josh's apps: every process that shares a name with one that owns a window (Brave's renderers count),
    /// outside any granted tree.
    fn app_groups(&self, i: &In, by_pid: &HashMap<u32, &Proc>, use_pct: &HashMap<u32, f64>, granted: &HashSet<u32>) -> Vec<App> {
        let names: HashSet<String> = i.windowed.iter().filter(|p| !granted.contains(p)).filter_map(|p| by_pid.get(p)).map(|p| p.name.to_lowercase()).collect();
        let mut m: HashMap<String, App> = HashMap::new();
        for p in i.procs.iter().filter(|p| !granted.contains(&p.pid)) {
            let n = p.name.to_lowercase();
            if !names.contains(&n) { continue; }
            let a = m.entry(n.clone()).or_insert_with(|| App { name: p.name.clone(), pids: Vec::new(), cpu: 0.0, mb: 0.0 });
            a.pids.push(p.pid);
            a.cpu += use_pct.get(&p.pid).copied().unwrap_or(0.0) / i.cores.max(1.0);
            a.mb += p.private as f64 / 1048576.0;
        }
        m.into_values().collect()
    }
}

struct App { name: String, pids: Vec<u32>, cpu: f64, mb: f64 }

/// Every cap, lift and notice goes in `enforce.log` with its reason, one line each.
pub fn log(dir: &Path, now: f64, e: &Event) {
    use std::io::Write;
    let k = match e.kind { Kind::Cap => "cap", Kind::Lift => "lift", Kind::Flag => "flag", Kind::AppNotice => "app", Kind::AppEase => "app-ease", Kind::AppRestore => "app-restore" };
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join(LOG)) {
        let _ = writeln!(f, "{:.0} {} {}", now, k, e.msg.replace('\n', " "));
    }
}

#[cfg(test)]
mod enforce_tests {
    use super::*;

    #[derive(Default)]
    struct Fake { caps: Vec<(u32, Option<f64>, Option<f64>)>, lifted: Vec<u32>, prio: HashMap<u32, u32> }
    impl Os for Fake {
        fn cap(&mut self, pid: u32, c: Option<f64>, m: Option<f64>) -> Result<(), String> { self.caps.push((pid, c, m)); Ok(()) }
        fn lift(&mut self, pid: u32) { self.lifted.push(pid); }
        fn priority(&mut self, pid: u32) -> Option<u32> { Some(*self.prio.get(&pid).unwrap_or(&crate::sys::NORMAL)) }
        fn set_priority(&mut self, pid: u32, c: u32) -> Result<(), String> { self.prio.insert(pid, c); Ok(()) }
    }

    /// 100 ns units: `secs` of one core.
    const SEC: u64 = 10_000_000;
    fn proc(pid: u32, ppid: u32, name: &str, cpu_secs: f64, mb: u64) -> Proc {
        Proc { pid, ppid, name: name.into(), created: 100 + pid as u64, cpu: (cpu_secs * SEC as f64) as u64, private: mb << 20, io: 0, threads: 1 }
    }
    fn no_game(_: &str) -> bool { false }
    fn none_protected(n: &str) -> bool { n.starts_with("snifrig") }
    fn run(e: &mut Enforcer, os: &mut Fake, g: &Grants, now: f64, procs: &[Proc], windowed: &[u32], fg: Option<u32>, slow: Option<&str>) -> Vec<Event> {
        let w: HashSet<u32> = windowed.iter().copied().collect();
        let i = In { now, procs, cores: 16.0, total_mb: 65536.0, fg_pid: fg, windowed: &w, gaming: false, is_game: &no_game, is_protected: &none_protected, pressure: slow.map(String::from), peak: false };
        e.tick(os, g, &i)
    }
    fn grants() -> Grants { parse("{\"reserve_cpu_pct\":25,\"reserve_mem_mb\":16384}\n{\"name\":\"job.exe\",\"cpu_pct\":20,\"mem_mb\":4096}\n") }

    #[test]
    fn parses_grants_and_reserve() {
        let g = grants();
        assert_eq!((g.reserve_cpu_pct, g.reserve_mem_mb), (25.0, 16384.0));
        assert_eq!(g.list, vec![Grant { name: "job.exe".into(), pid: 0, cpu_pct: 20.0, mem_mb: 4096.0 }]);
    }

    #[test]
    fn josh_reserve_is_never_handed_out() {
        let mut g = parse("{\"name\":\"a\",\"cpu_pct\":60,\"mem_mb\":30000}\n{\"name\":\"b\",\"cpu_pct\":60,\"mem_mb\":30000}\n");
        g.clamp(65536.0);
        let (cpu, mem): (f64, f64) = (g.list.iter().map(|x| x.cpu_pct).sum(), g.list.iter().map(|x| x.mem_mb).sum());
        assert!(cpu <= 76.0, "75% left after the 25% reserve (+1% floor): {}", cpu);
        assert!(mem <= 49152.0 + 256.0, "48 GB left after the 16 GB reserve: {}", mem);
        assert_eq!(g.list[0].cpu_pct, 60.0);
        assert_eq!(g.list[1].cpu_pct, 15.0);
    }

    /// The done-when test: a job over its grant during a slowdown is capped, then lifted, and the log says so.
    #[test]
    fn job_over_grant_is_capped_in_a_slowdown_and_lifted_after() {
        let (mut e, mut os, g) = (Enforcer::default(), Fake::default(), grants());
        let dir = std::env::temp_dir().join(format!("snifrig-enforce-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::remove_file(dir.join(LOG));
        let mut all = Vec::new();
        // job.exe + one child burn 8 cores of 16 (50% of the machine) against a 20% grant, 6 GB against 4.
        for t in 0..4 {
            let s = t as f64 * 2.0;
            let procs = [proc(10, 1, "job.exe", s * 4.0, 3000), proc(11, 10, "worker.exe", s * 4.0, 3000), proc(1, 0, "ferry.exe", 0.0, 50)];
            all.extend(run(&mut e, &mut os, &g, 1000.0 + s, &procs, &[], None, Some("input is lagging")));
        }
        assert!(all.iter().any(|x| x.kind == Kind::Cap && x.msg.contains("capped job.exe")), "{:?}", all);
        let caps: Vec<_> = os.caps.iter().filter(|c| c.0 == 10 || c.0 == 11).collect();
        assert!(caps.iter().any(|c| c.0 == 11), "child is capped too");
        let cpu: f64 = os.caps.iter().rev().take(2).filter_map(|c| c.1).sum();
        assert!(cpu <= 20.5, "tree stays inside its 20% grant: {}", cpu);
        assert!(!os.caps.iter().any(|c| c.0 == 1), "ferry itself is not in the job's tree");
        // The slowdown ends: held cap is lifted after the calm period.
        let procs = [proc(10, 1, "job.exe", 100.0, 3000), proc(11, 10, "worker.exe", 100.0, 3000)];
        let mut lifted = Vec::new();
        for t in 0..5 { lifted.extend(run(&mut e, &mut os, &g, 1010.0 + t as f64 * 10.0, &procs, &[], None, None)); }
        assert!(lifted.iter().any(|x| x.kind == Kind::Lift && x.msg.contains("job.exe")), "{:?}", lifted);
        os.lifted.sort();
        assert_eq!(os.lifted, vec![10, 11]);
        for x in all.iter().chain(lifted.iter()) { log(&dir, 1.0, x); }
        let text = std::fs::read_to_string(dir.join(LOG)).unwrap();
        assert!(text.contains(" cap capped job.exe") && text.contains(" lift lifted the cap on job.exe"), "{}", text);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nothing_is_capped_when_the_machine_is_fine() {
        let (mut e, mut os, g) = (Enforcer::default(), Fake::default(), grants());
        for t in 0..4 { let s = t as f64 * 2.0; run(&mut e, &mut os, &g, 1000.0 + s, &[proc(10, 1, "job.exe", s * 8.0, 9000)], &[], None, None); }
        assert!(os.caps.is_empty());
    }

    #[test]
    fn heavy_process_without_a_grant_is_flagged_once_and_held_to_background_share() {
        let (mut e, mut os, g) = (Enforcer::default(), Fake::default(), grants());
        let mut all = Vec::new();
        for t in 0..6 { let s = t as f64 * 2.0; all.extend(run(&mut e, &mut os, &g, 1000.0 + s, &[proc(50, 1, "mystery.exe", s * 8.0, 500)], &[], None, Some("the CPU is 95% busy"))); }
        assert_eq!(all.iter().filter(|x| x.kind == Kind::Flag).count(), 1, "flagged once");
        assert_eq!(os.caps.iter().filter(|c| c.0 == 50).count(), 1);
        assert_eq!(os.caps[0].1, Some(BACKGROUND_PCT));
    }

    /// A build Josh starts in his terminal (cargo under a windowed shell) is his, not ungranted.
    #[test]
    fn build_started_from_a_terminal_is_left_alone() {
        let (mut e, mut os, g) = (Enforcer::default(), Fake::default(), grants());
        let mut all = Vec::new();
        for t in 0..6 {
            let s = t as f64 * 2.0;
            let procs = [proc(30, 1, "windowsterminal.exe", 0.0, 100), proc(31, 30, "pwsh.exe", 0.0, 100), proc(50, 31, "cargo.exe", s * 8.0, 500)];
            all.extend(run(&mut e, &mut os, &g, 1000.0 + s, &procs, &[30], Some(30), Some("the CPU is 95% busy")));
        }
        assert!(!all.iter().any(|x| x.kind == Kind::Flag) && !os.caps.iter().any(|c| c.0 == 50), "{:?}", all);
    }

    /// No grants.jsonl (Ferryman is not granting here yet): nothing is flagged or capped as "no grant".
    #[test]
    fn no_grants_file_means_nothing_is_ungranted() {
        let (mut e, mut os, g) = (Enforcer::default(), Fake::default(), Grants::default());
        let mut all = Vec::new();
        for t in 0..6 { let s = t as f64 * 2.0; all.extend(run(&mut e, &mut os, &g, 1000.0 + s, &[proc(50, 1, "cargo.exe", s * 8.0, 500)], &[], None, Some("the CPU is 95% busy"))); }
        assert!(all.is_empty() && os.caps.is_empty(), "{:?}", all);
    }

    #[test]
    fn background_app_that_causes_a_slowdown_is_named_once_and_eased() {
        let (mut e, mut os, g) = (Enforcer::default(), Fake::default(), Grants::default());
        let mut all = Vec::new();
        for t in 0..3 {
            let s = t as f64 * 2.0;
            // Brave: window in pid 70, renderer pid 71, 6.5 GB together; the editor (pid 80) is in front.
            let procs = [proc(70, 1, "brave.exe", s, 1500), proc(71, 70, "brave.exe", s, 5000), proc(80, 1, "code.exe", s, 800)];
            all.extend(run(&mut e, &mut os, &g, 1000.0 + s, &procs, &[70, 80], Some(80), Some("only 2.0 GB of memory is free")));
        }
        let notes: Vec<_> = all.iter().filter(|x| x.kind == Kind::AppNotice).collect();
        assert_eq!(notes.len(), 1, "one notice: {:?}", all);
        assert!(notes[0].msg.starts_with("Brave is using 6.3 GB of memory"), "{}", notes[0].msg);
        assert_eq!(os.prio.get(&70), Some(&crate::sys::BELOW_NORMAL));
        assert_eq!(os.prio.get(&71), Some(&crate::sys::BELOW_NORMAL));
        assert!(!os.prio.contains_key(&80), "the app in front is untouched");
        assert!(os.caps.is_empty(), "never a memory cap on Josh's apps");
        // He switches to it: priority comes back.
        let procs = [proc(70, 1, "brave.exe", 9.0, 1500), proc(71, 70, "brave.exe", 9.0, 5000), proc(80, 1, "code.exe", 9.0, 800)];
        let back = run(&mut e, &mut os, &g, 1010.0, &procs, &[70, 80], Some(70), Some("only 2.0 GB of memory is free"));
        assert!(back.iter().any(|x| x.kind == Kind::AppRestore), "{:?}", back);
        assert_eq!(os.prio.get(&70), Some(&crate::sys::NORMAL));
    }

    #[test]
    fn app_in_front_is_named_but_not_eased_and_games_are_left_alone() {
        let (mut e, mut os, g) = (Enforcer::default(), Fake::default(), Grants::default());
        let procs = [proc(70, 1, "brave.exe", 0.0, 6000)];
        let ev = run(&mut e, &mut os, &g, 1000.0, &procs, &[70], Some(70), Some("input is lagging"));
        assert!(ev.iter().any(|x| x.kind == Kind::AppNotice));
        assert!(os.prio.is_empty());
        let w: HashSet<u32> = [90].into_iter().collect();
        let procs = [proc(90, 1, "game.exe", 0.0, 9000), proc(91, 1, "x.exe", 0.0, 10)];
        let isg = |n: &str| n == "game.exe";
        let i = In { now: 1000.0, procs: &procs, cores: 16.0, total_mb: 65536.0, fg_pid: Some(91), windowed: &w, gaming: false, is_game: &isg, is_protected: &none_protected, pressure: Some("input is lagging".into()), peak: false };
        let ev = Enforcer::default().tick(&mut os, &g, &i);
        assert!(ev.is_empty() && os.prio.is_empty(), "a game is never touched or blamed: {:?}", ev);
    }

    /// The real Windows calls: cap a real spinning process's CPU and memory, then lift both.
    #[cfg(windows)]
    #[test]
    fn real_process_can_be_capped_and_lifted() {
        let mut child = std::process::Command::new("cmd").args(["/c", "for /l %i in (0,0,1) do @rem"]).stdout(std::process::Stdio::null()).spawn().unwrap();
        let pid = child.id();
        let mut os = SysOs;
        let r = os.cap(pid, Some(5.0), Some(512.0));
        os.lift(pid);
        let _ = child.kill();
        assert!(r.is_ok(), "{:?}", r);
    }
}
