//! Footprint budget. Replays one day of the monitor's state at the real rate (one tick a minute)
//! through its own data structures (leak::Series, leak::judge, loads::Loads): 500 processes with
//! two counters each (pm:, ph:) plus the global series. Checks the heap that state holds and the
//! time the day's ticks take. CI runs it on both jobs in .github/workflows/build.yml.
//! ponytail: heap bytes from a counting allocator, not OS resident pages, so the number is the
//! same on every runner; CPU is measured as wall time of one thread, an upper bound on CPU time.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use snifrig::leak::{judge, Series};
use snifrig::loads::Loads;

struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 { LIVE.fetch_add(l.size(), Ordering::Relaxed); System.alloc(l) }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) { LIVE.fetch_sub(l.size(), Ordering::Relaxed); System.dealloc(p, l) }
}
#[global_allocator]
static ALLOC: Counting = Counting;

const PROCS: usize = 500;
const TICKS: usize = 1440; // one day at 60 s

/// Heap the monitor state may hold after a day of ticks (1003 series, 1440 samples each).
/// Measured 2026-12-07 at 31.52 MB (release); budget = actual + 25%. The 15 MB first guess was
/// too low: VecDeque rounds each series' buffer up to 2048 slots.
const BUDGET_MB: f64 = 39.40;
/// CPU time for one day of ticks on the CI runner.
const CPU_BUDGET_S: f64 = 2.0;

/// Deterministic value for series k at tick i: a flat counter with small wobble, and every
/// hundredth process leaking so the leak rule's full path runs too.
fn value(k: usize, i: usize) -> f64 {
    let wobble = ((i * 31 + k * 17) % 13) as f64;
    if k % 200 == 0 { 50.0 + i as f64 * 0.8 + wobble } else { 300.0 + (k % 7) as f64 * 40.0 + wobble }
}

#[test]
fn footprint_within_budget() {
    let mut keys: Vec<String> = (0..PROCS).flat_map(|p| [format!("pm:app{}.exe#{}", p % 40, 1000 + p), format!("ph:app{}.exe#{}", p % 40, 1000 + p)]).collect();
    keys.extend(["g:paged", "g:commit", "g:Proc_per_min"].map(String::from));

    let before = LIVE.load(Ordering::Relaxed);
    let t0 = Instant::now();
    let mut map: HashMap<String, Series> = HashMap::new();
    let mut loads = Loads::default();
    let mut alerts = 0usize;
    for i in 0..TICKS {
        let t = 1.8e9 + i as f64 * 60.0;
        for (k, key) in keys.iter().enumerate() {
            let x = value(k, i);
            match map.get_mut(key) {
                Some(s) => s.push(t, x, i as u64),
                None => { let mut s = Series::new(); s.push(t, x, i as u64); map.insert(key.clone(), s); }
            }
        }
        for (k, s) in map.iter_mut() {
            if judge(k, s, &mut loads, t).1.is_some() { alerts += 1; }
        }
    }
    let cpu_s = t0.elapsed().as_secs_f64();
    let used_mb = (LIVE.load(Ordering::Relaxed) - before) as f64 / 1_048_576.0;
    eprintln!("footprint: {} series, {:.2} MB heap (budget {:.2}), {:.2} s for {} ticks (budget {:.1} s), {} alerts",
        map.len(), used_mb, BUDGET_MB, cpu_s, TICKS, CPU_BUDGET_S, alerts);

    assert!(used_mb <= BUDGET_MB, "monitor state holds {used_mb:.2} MB, budget {BUDGET_MB} MB");
    // The CPU budget is for the shipped build: CI runs this with --release, and a debug build is
    // several times slower by design.
    if !cfg!(debug_assertions) {
        assert!(cpu_s <= CPU_BUDGET_S, "one day of ticks took {cpu_s:.2} s, budget {CPU_BUDGET_S} s");
    }
}
