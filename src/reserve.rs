//! The away reserve test (`snifrig reserve-test [--secs N] [--dir D]`): can a Ferryman job use everything
//! but one core and 4 GB of RAM and still leave the desktop usable? It loads all but one core, and fills
//! RAM down to 4 GB free, for N seconds (default 60), sampling the feel meter the whole time: how late a
//! 250 ms sleep wakes (the scheduler), and how fast the app in front answers a do-nothing message. A
//! 15 s baseline with nothing loaded comes first. Pass under load: the 95th percentile of the lateness is
//! at most 30 ms and of the app answer at most 100 ms. The result goes to `reserve.json`, which the monitor
//! reads as `safe_reserve`; a failed test leaves the full reserve in place. Run it with Josh at the PC.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const LAG_P95_MS: f64 = 30.0;
pub const APP_P95_MS: f64 = 100.0;
const KEEP_FREE_MB: f64 = 4096.0;
const BASELINE_SECS: f64 = 15.0;

fn p95(v: &mut [f64]) -> f64 {
    if v.is_empty() { return 0.0; }
    v.sort_by(|a, b| a.total_cmp(b));
    v[((v.len() as f64 * 0.95).ceil() as usize).max(1) - 1]
}

/// Feel-meter samples for `secs`: (scheduler lateness ms, app answer ms when there is a window).
fn sample(secs: f64) -> (Vec<f64>, Vec<f64>) {
    let (mut lag, mut app) = (Vec::new(), Vec::new());
    let end = Instant::now() + Duration::from_secs_f64(secs);
    while Instant::now() < end {
        let s = Instant::now();
        std::thread::sleep(Duration::from_millis(250));
        lag.push((s.elapsed().as_secs_f64() * 1000.0 - 250.0).max(0.0));
        let a = crate::probe::app_ping_ms();
        if a > 0.0 { app.push(a); }
    }
    (lag, app)
}

/// `snifrig reserve-test`. None for other args.
pub fn cli(args: &[String]) -> Option<i32> {
    if args.first().map(String::as_str) != Some("reserve-test") { return None; }
    let rest = &args[1..];
    let dir = rest.iter().position(|a| a == "--dir").and_then(|i| rest.get(i + 1)).map(std::path::PathBuf::from).unwrap_or_else(crate::default_dir);
    let secs = rest.iter().position(|a| a == "--secs").and_then(|i| rest.get(i + 1)).and_then(|v| v.parse::<f64>().ok()).unwrap_or(60.0);
    Some(run(&dir, secs))
}

pub fn run(dir: &Path, secs: f64) -> i32 {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    if cores < 2 {
        println!("reserve-test: one core here, nothing to leave free; no result written");
        return 1;
    }
    println!("baseline: {:.0} s with nothing loaded ...", BASELINE_SECS);
    let (mut base_lag, _) = sample(BASELINE_SECS);
    let (free, _total) = crate::machinestate::ram_mb();
    let hold_mb = free - KEEP_FREE_MB;
    let stop = Arc::new(AtomicBool::new(false));
    let workers: Vec<_> = (0..cores - 1).map(|_| {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let mut x = 1u64;
            while !stop.load(Ordering::Relaxed) {
                for i in 0..200_000u64 { x = x.wrapping_mul(6364136223846793005).wrapping_add(i); }
                std::hint::black_box(x);
            }
        })
    }).collect();
    // Fill RAM down to 4 GB free: a non-zero fill touches every page, so the memory is really held.
    let hog: Option<Vec<u8>> = (hold_mb >= 256.0).then(|| vec![1u8; (hold_mb * 1048576.0) as usize]);
    println!("load: {} of {} cores busy, {:.0} MB of RAM held ({} MB free kept) for {:.0} s ...",
        cores - 1, cores, if hog.is_some() { hold_mb } else { 0.0 }, KEEP_FREE_MB, secs);
    let (mut load_lag, mut load_app) = sample(secs);
    stop.store(true, Ordering::Relaxed);
    for w in workers { let _ = w.join(); }
    std::hint::black_box(&hog);
    drop(hog);

    let (base_p95, load_p95) = (p95(&mut base_lag), p95(&mut load_lag));
    let app_p95 = p95(&mut load_app);
    let app_ok = load_app.is_empty() || app_p95 <= APP_P95_MS; // no window to ask: judged on lateness alone
    let pass = load_p95 <= LAG_P95_MS && app_ok;
    let t = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    let json = format!("{{\"pass\":{},\"cores\":1,\"ram_mb\":{:.0},\"tested_at\":{:.0},\"seconds\":{:.0},\"loaded_cores\":{},\"loaded_ram_mb\":{:.0},\"baseline_lag_p95_ms\":{:.1},\"load_lag_p95_ms\":{:.1},\"load_app_p95_ms\":{:.0}}}",
        pass, KEEP_FREE_MB, t, secs, cores - 1, if hold_mb >= 256.0 { hold_mb } else { 0.0 }, base_p95, load_p95, app_p95);
    if let Err(e) = crate::machinestate::atomic_write(&dir.join("reserve.json"), &json) { eprintln!("reserve-test: cannot write reserve.json: {}", e); return 1; }
    println!("lateness p95: {:.1} ms nothing loaded, {:.1} ms under load (pass at most {:.0})", base_p95, load_p95, LAG_P95_MS);
    if load_app.is_empty() { println!("app answer: no window to ask, not judged"); } else { println!("app answer p95 under load: {:.0} ms (pass at most {:.0})", app_p95, APP_P95_MS); }
    println!("{}", if pass { "PASS: 1 core and 4 GB can be left to Ferryman; safe_reserve now reads 1 core, 4096 MB" }
        else { "FAIL: the desktop was not responsive enough; the full reserve (a quarter of the cores, 16 GB) stays" });
    if pass { 0 } else { 3 }
}
