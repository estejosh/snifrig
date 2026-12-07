//! Leak test bench. Replays leaks and normal-day loads, one sample a minute shaped like what the
//! monitor records, through the monitor's own leak rule (leak::judge), and scores each run:
//! caught, missed, false alert. `cargo run --example bench` prints the table; examples/leaker.rs
//! makes the same leaks for real on a test PC.
//! ponytail: traces are modelled shapes, not recordings; swap in recorded cycles once the
//! nightly run on beastly keeps them.

use std::collections::HashMap;

use crate::leak::{judge, Series};
use crate::loads::Loads;

/// One run: the series it feeds (value per minute, NaN = process not running) and, for a
/// leak, the key prefix an alert must name to count as caught.
pub struct Scenario { pub name: &'static str, pub leak: Option<&'static str>, pub series: Vec<(String, Vec<f64>)> }

pub struct Outcome { pub name: &'static str, pub leak: Option<&'static str>, pub alerts: Vec<(String, u32)> }

impl Outcome {
    fn hits(&self, k: &str) -> bool { self.leak.is_some_and(|l| k.starts_with(l)) }
    pub fn caught(&self) -> bool { self.alerts.iter().any(|a| self.hits(&a.0)) }
    pub fn false_alerts(&self) -> usize { self.alerts.iter().filter(|a| !self.hits(&a.0)).count() }
}

pub fn run(sc: &Scenario) -> Outcome {
    let t0 = 1.8e9; // unix time far from 0, like the monitor's clock
    let (mut map, mut loads, mut alerts) = (HashMap::<String, Series>::new(), Loads::default(), Vec::new());
    let n = sc.series.iter().map(|s| s.1.len()).max().unwrap_or(0);
    for i in 0..n {
        let t = t0 + i as f64 * 60.0;
        for (k, v) in &sc.series {
            match v.get(i) {
                Some(x) if !x.is_nan() => map.entry(k.clone()).or_insert_with(Series::new).push(t, *x, i as u64),
                _ => { map.remove(k); } // process gone: the monitor drops its series too
            }
        }
        for (k, s) in map.iter_mut() {
            if judge(k, s, &mut loads, t).1.is_some() { alerts.push((k.clone(), i as u32)); }
        }
    }
    alerts.sort();
    Outcome { name: sc.name, leak: sc.leak, alerts }
}

/// Small fixed-seed noise in [-1, 1), so every run scores the same.
struct Noise(u64);
impl Noise {
    fn next(&mut self) -> f64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 11) as f64 / (1u64 << 52) as f64 - 1.0
    }
}

/// `mins` samples of f(minute) plus noise of +-jitter; f returns NaN while the process is not running.
fn trace(seed: u64, mins: usize, jitter: f64, f: impl Fn(f64) -> f64) -> Vec<f64> {
    let mut r = Noise(seed);
    (0..mins).map(|m| { let x = f(m as f64); x + r.next() * jitter }).collect()
}

fn s(k: &str, v: Vec<f64>) -> (String, Vec<f64>) { (k.to_string(), v) }

/// Process alive from minute a (inclusive) to b (exclusive).
fn alive(m: f64, a: f64, b: f64, x: f64) -> f64 { if m >= a && m < b { x } else { f64::NAN } }

/// One cargo build of 75 minutes: 12 compile units, one every 5 minutes, each with 4 rustc children
/// alive for 4 minutes. Commit and private memory step up per unit; link at 62-66, then exit.
/// Handles rise with the children and fall back. Spawns come in bursts, never near 120 a minute.
fn long_build() -> Vec<(String, Vec<f64>)> {
    const MINS: usize = 75;
    const UNITS: usize = 12;
    let start = |k: usize| (2 + 5 * k) as f64;
    let in_unit = move |m: f64| (0..UNITS).any(|k| m >= start(k) && m < start(k) + 4.0);
    let started = move |m: f64| (0..UNITS).filter(|&k| m >= start(k)).count() as f64;
    let link = |m: f64| (62.0..66.0).contains(&m);
    let mut v = vec![
        s("pm:cargo.exe#7400", trace(30, MINS, 5.0, |_| 120.0)),
        s("ph:cargo.exe#7400", trace(31, MINS, 8.0, move |m| 380.0 + if in_unit(m) { 160.0 } else { 0.0 })),
        s("pm:link.exe#7600", trace(32, MINS, 20.0, move |m| alive(m, 62.0, 66.0, 800.0 + 300.0 * (m - 62.0)))),
        s("g:commit", trace(33, MINS, 200.0, move |m| {
            16_000.0 + if m >= 66.0 { 200.0 } else if link(m) { 1_500.0 } else { 800.0 * started(m) }
        })),
        s("g:Proc_per_min", trace(40, MINS, 8.0, move |m| {
            if (0..UNITS).any(|k| m == start(k)) { 90.0 } else if link(m) { 60.0 } else if in_unit(m) { 35.0 } else { 20.0 }
        })),
    ];
    for k in 0..UNITS {
        for j in 0..4 {
            let (a, i) = (start(k), 4 * k + j);
            v.push(s(&format!("pm:rustc.exe#{}", 7500 + i), trace(200 + i as u64, MINS, 10.0, move |m| alive(m, a, a + 4.0, 300.0 + 250.0 * (m - a)))));
        }
    }
    v
}

/// The five leaks (M1's four, and M2's rotation) and the normal-day loads. Leak rates match
/// examples/leaker.rs defaults. Spawn churn is scored per owner (sp: series), as the monitor keys it.
pub fn scenarios() -> Vec<Scenario> {
    const LEAK: usize = 180; // 3 hours
    const DAY: usize = 360; // 6 hours
    let h = |m: f64| m / 60.0;
    vec![
        Scenario { name: "leak: handles", leak: Some("ph:leaker.exe"), series: vec![
            s("ph:leaker.exe#4100", trace(1, LEAK, 5.0, |m| 300.0 + 3000.0 * h(m))),
            s("ph:explorer.exe#900", trace(2, LEAK, 30.0, |_| 2500.0)),
        ]},
        Scenario { name: "leak: private memory", leak: Some("pm:leaker.exe"), series: vec![
            s("pm:leaker.exe#4200", trace(3, LEAK, 2.0, |m| 50.0 + 400.0 * h(m))),
            s("pm:chrome.exe#1200", trace(4, LEAK, 40.0, |_| 800.0)),
        ]},
        // Children exit cleanly, so nothing piles up: only the owner's spawn rate shows it.
        Scenario { name: "leak: spawn loop", leak: Some("sp:leaker.exe"), series: vec![
            s("sp:leaker.exe#4000", trace(5, LEAK, 20.0, |_| 300.0)),
            s("tag:Toke", trace(7, LEAK, 0.3, |_| 60.0)),
        ]},
        // One parent starts three different short-lived children in turn: 100 a minute each, which
        // per child is under the 120 line. Charged to the parent it is 300, one owner, one card.
        Scenario { name: "leak: rotation (3 children)", leak: Some("sp:leaker.exe"), series: {
            let kid = |seed: u64| trace(seed, LEAK, 10.0, |_| 100.0);
            let (a, b, c) = (kid(30), kid(31), kid(32));
            vec![s("sp:leaker.exe#4400", (0..LEAK).map(|i| a[i] + b[i] + c[i]).collect())]
        }},
        Scenario { name: "leak: kernel pool (Toke)", leak: Some("tag:Toke"), series: vec![
            s("tag:Toke", trace(8, LEAK, 0.2, |m| 60.0 + 40.0 * h(m))),
            s("g:paged", trace(9, LEAK, 3.0, |m| 900.0 + 40.0 * h(m))),
            s("sp:leaker.exe#4500", trace(10, LEAK, 5.0, |_| 30.0)),
        ]},
        // A model server loading checkpoints in chunks over 12 minutes, restarted twice.
        Scenario { name: "normal: model load", leak: None, series: {
            let load = |m: f64, a: f64| 300.0 + 20_000.0 * ((m - a).clamp(0.0, 12.0) / 3.0).floor() / 4.0;
            vec![
                s("pm:python.exe#5100", trace(11, DAY, 30.0, |m| alive(m, 0.0, 120.0, load(m, 10.0)))),
                s("pm:python.exe#5101", trace(12, DAY, 30.0, |m| alive(m, 125.0, 240.0, load(m, 130.0)))),
                s("pm:python.exe#5102", trace(13, DAY, 30.0, |m| alive(m, 245.0, 360.0, load(m, 250.0)))),
            ]
        }},
        // cargo build twice: short-lived rustc and link.exe, commit swings, spawn rate up.
        Scenario { name: "normal: rustc build", leak: None, series: {
            let building = |m: f64| (60.0..90.0).contains(&m) || (200.0..230.0).contains(&m);
            let mut v = vec![
                s("g:commit", trace(14, DAY, 300.0, move |m| 18_000.0 + if building(m) { 2_000.0 + 4_000.0 * ((m % 6.0) / 6.0) } else { 0.0 })),
                s("sp:cargo.exe#5300", trace(15, DAY, 10.0, move |m| if building(m) { 150.0 } else { 20.0 })),
                s("pm:cargo.exe#5300", trace(16, DAY, 5.0, |m| alive(m, 55.0, 235.0, 150.0))),
            ];
            for (i, a) in (60..87).step_by(3).chain((200..227).step_by(3)).enumerate() {
                let a = a as f64;
                v.push(s(&format!("pm:rustc.exe#{}", 6000 + i), trace(100 + i as u64, DAY, 10.0, move |m| alive(m, a, a + 3.0, 200.0 + 450.0 * (m - a)))));
            }
            v.push(s("pm:link.exe#6100", trace(17, DAY, 20.0, |m| alive(m, 85.0, 90.0, 1_000.0 + 400.0 * (m - 85.0)))));
            v
        }},
        Scenario { name: "normal: long cargo build", leak: None, series: long_build() },
        // A build tool starts a compiler for every unit, 150 a minute, for a 40-minute build. Under an
        // hour, so it must not read as a storm (it holds 120+ for 40 of the last 60 minutes).
        Scenario { name: "normal: make compilers", leak: None, series: vec![
            s("sp:make.exe#7200", trace(23, DAY, 10.0, |m| if (120.0..160.0).contains(&m) { 150.0 } else { 20.0 })),
        ]},
        // Loads a level to 6 GB, then plays for hours with slow drift and level swaps.
        Scenario { name: "normal: a game", leak: None, series: vec![
            s("pm:game.exe#6500", trace(18, DAY, 60.0, |m| alive(m, 30.0, 330.0, if m < 33.0 { 2_000.0 * (m - 29.0) } else { 6_000.0 + 120.0 * h(m - 33.0) - 400.0 * (((m - 33.0) / 40.0).floor() % 2.0) }))),
            s("ph:game.exe#6500", trace(19, DAY, 40.0, |m| alive(m, 30.0, 330.0, 3_500.0 + 600.0 * h(m - 30.0)))),
            s("g:nonpaged", trace(20, DAY, 5.0, |_| 600.0)),
        ]},
        // WSL starts and the Linux page cache fills: vmmemWSL climbs to 8 GB and stays.
        Scenario { name: "normal: WSL start", leak: None, series: vec![
            s("pm:vmmemWSL#7000", trace(21, DAY, 20.0, |m| alive(m, 20.0, 360.0, 8_000.0 * (1.0 - (-(m - 20.0) / 6.0).exp())))),
            s("g:commit", trace(22, DAY, 50.0, |m| 18_000.0 + if m >= 20.0 { 8_000.0 * (1.0 - (-(m - 20.0) / 6.0).exp()) } else { 0.0 })),
        ]},
        // A browser opening 100 tabs over 20 minutes (a renderer per four tabs, 25 of them), then
        // idling for an hour. Each renderer and the main process climb and level off; three
        // renderers are recycled at 40, 52 and 60 min, each replaced a minute later.
        Scenario { name: "normal: browser 100 tabs", leak: None, series: {
            let ramp = |m: f64, a: f64| ((m - a) / 5.0).clamp(0.0, 1.0);
            let mut lives: Vec<(u64, f64, f64)> = (0..25).map(|i| (7100 + i as u64, i as f64 * 0.8, 80.0)).collect();
            for (i, exit) in [(4usize, 40.0), (11, 52.0), (19, 60.0)] {
                lives[i].2 = exit;
                lives.push((7200 + i as u64, exit + 1.0, 80.0));
            }
            let mut v = vec![
                s("pm:chrome.exe#7000", trace(23, DAY, 25.0, |m| alive(m, 0.0, 80.0, 400.0 + 400.0 * (m.min(20.0) / 20.0)))),
                s("ph:chrome.exe#7000", trace(24, DAY, 20.0, |m| alive(m, 0.0, 80.0, 900.0 + 600.0 * (m.min(20.0) / 20.0)))),
                s("g:Proc_per_min", trace(25, DAY, 2.0, |m| if m < 20.0 { 6.0 } else { 1.0 })),
            ];
            for (k, &(pid, a, b)) in lives.iter().enumerate() {
                v.push(s(&format!("pm:chrome.exe#{pid}"), trace(200 + k as u64, DAY, 20.0, move |m| alive(m, a, b, 60.0 + 120.0 * ramp(m, a)))));
                v.push(s(&format!("ph:chrome.exe#{pid}"), trace(300 + k as u64, DAY, 15.0, move |m| alive(m, a, b, 200.0 + 500.0 * ramp(m, a)))));
            }
            v
        }},
        // Windows Update for 90 minutes: TiWorker commits and holds in four steps of 800 MB,
        // 15 minutes apart; a burst of short-lived children at minutes 30 to 35; the commit is
        // released at minute 88 and TiWorker exits at 90.
        Scenario { name: "normal: Windows Update", leak: None, series: {
            let steps = |m: f64| [10.0, 25.0, 40.0, 55.0].iter().filter(|&&t| m >= t).count() as f64;
            let mut v = vec![
                s("g:commit", trace(30, DAY, 300.0, move |m| if m >= 88.0 { 18_000.0 } else { 18_000.0 + 800.0 * steps(m) })),
                s("pm:TiWorker.exe#8100", trace(31, DAY, 20.0, move |m| alive(m, 0.0, 90.0, 150.0 + 200.0 * steps(m)))),
                s("g:Proc_per_min", trace(32, DAY, 3.0, |m| if (30.0..35.0).contains(&m) { 90.0 } else { 4.0 })),
            ];
            for i in 0..6u64 {
                let a = 30.0 + i as f64;
                v.push(s(&format!("pm:UsoClient.exe#{}", 8200 + i), trace(40 + i, DAY, 10.0, move |m| alive(m, a, a + 2.0, 40.0 + 10.0 * (m - a)))));
            }
            v
        }},
    ]
}

/// The score table, one line per run, then the totals.
pub fn table(out: &[Outcome]) -> String {
    let mut t = String::new();
    for o in out {
        let verdict = match (o.leak, o.caught()) { (Some(_), true) => "caught", (Some(_), false) => "MISSED", (None, _) => "-" };
        let first = o.alerts.iter().find(|a| o.hits(&a.0)).map(|a| format!(" after {} min", a.1)).unwrap_or_default();
        let fa: Vec<String> = o.alerts.iter().filter(|a| !o.hits(&a.0)).map(|a| format!("{} @{}m", a.0, a.1)).collect();
        t.push_str(&format!("{:<28} {:<6}{:<14} false alerts: {}{}\n", o.name, verdict, first, fa.len(), if fa.is_empty() { String::new() } else { format!(" ({})", fa.join(", ")) }));
    }
    let leaks = out.iter().filter(|o| o.leak.is_some()).count();
    t.push_str(&format!("caught {} of {} leaks, missed {}, false alerts {}\n",
        out.iter().filter(|o| o.caught()).count(), leaks, out.iter().filter(|o| o.leak.is_some() && !o.caught()).count(),
        out.iter().map(|o| o.false_alerts()).sum::<usize>()));
    t
}

#[cfg(test)]
mod t {
    use super::*;

    #[test]
    fn bench_scores() {
        let out: Vec<Outcome> = scenarios().iter().map(run).collect();
        println!("{}", table(&out));
        assert!(out.iter().filter(|o| o.leak.is_some()).all(Outcome::caught), "every leak caught");
        // M2: 5 of 5 caught, 0 false alerts (before per-owner keying: 4 of 4 and 0). Keep it there.
        assert_eq!(out.iter().filter(|o| o.leak.is_some()).count(), 5);
        assert_eq!(out.iter().map(|o| o.false_alerts()).sum::<usize>(), 0, "no false alerts");
        // Caught within the first hour of a leak.
        for o in out.iter().filter(|o| o.leak.is_some()) {
            assert!(o.alerts.iter().any(|a| o.hits(&a.0) && a.1 <= 60), "{} caught late", o.name);
        }
        // The rotation leaker is one owner: every alert it raises is the same card's key.
        let rot = out.iter().find(|o| o.name == "leak: rotation (3 children)").expect("rotation run");
        let owners: std::collections::HashSet<&str> = rot.alerts.iter().map(|a| a.0.as_str()).collect();
        assert_eq!(owners.len(), 1, "one card, one owner: {:?}", rot.alerts);
    }

    #[test]
    fn scoring_counts_caught_missed_and_false() {
        let o = Outcome { name: "x", leak: Some("pm:a"), alerts: vec![("pm:a#1".into(), 9), ("pm:b#2".into(), 3)] };
        assert!(o.caught());
        assert_eq!(o.false_alerts(), 1);
        let o = Outcome { name: "y", leak: None, alerts: vec![("g:commit".into(), 5)] };
        assert!(!o.caught());
        assert_eq!(o.false_alerts(), 1);
        assert!(table(&[o]).ends_with("caught 0 of 0 leaks, missed 0, false alerts 1\n"));
    }
}
