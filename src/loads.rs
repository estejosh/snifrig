//! Model loads vs leaks, learned. An AI app (ComfyUI, a model server) climbs fast to the size
//! of its models and then stays flat; a leak keeps climbing. snifrig watches each program's
//! fast climbs: once one levels off, its size is remembered (loads.tsv). After two such climbs
//! to about the same size, the next one is a known load, not a leak. Growing past what it
//! learned is still reported.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

/// A climb must add this much before it counts as a load worth learning.
const MIN_RISE_MB: f64 = 1024.0;
/// Flat: grows slower than this over the recent samples.
const FLAT_MB_H: f64 = 200.0;
/// A load is "the same" if it ends within this share of the size learned.
const SLACK: f64 = 1.15;
/// Climbs seen before a size is trusted as a load.
const TRUST_AFTER: u32 = 2;

#[derive(Default)]
pub struct Loads { map: HashMap<String, (f64, u32)> }

impl Loads {
    pub fn open(dir: &Path) -> Self {
        let map = fs::read_to_string(dir.join("loads.tsv")).unwrap_or_default().lines().filter_map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            Some((f.first()?.to_string(), (f.get(1)?.parse().ok()?, f.get(2)?.parse().ok()?)))
        }).collect();
        Loads { map }
    }

    pub fn save(&self, dir: &Path) {
        let s: String = self.map.iter().map(|(k, v)| format!("{}\t{:.0}\t{}\n", k, v.0, v.1)).collect();
        let tmp = dir.join("loads.tsv.tmp");
        if fs::write(&tmp, s).is_ok() { let _ = fs::rename(&tmp, dir.join("loads.tsv")); }
    }

    /// A climb by `name` levelled off at `mb`: remember it.
    pub fn learn(&mut self, name: &str, mb: f64) {
        let e = self.map.entry(name.to_lowercase()).or_insert((0.0, 0));
        // A much bigger plateau than before restarts the count at the new size.
        if e.1 > 0 && mb > e.0 * SLACK { *e = (mb, 1); } else { e.0 = e.0.max(mb); e.1 += 1; }
    }

    /// Is `mb` within a size this program has loaded to before, often enough to trust?
    pub fn known(&self, name: &str, mb: f64) -> Option<f64> {
        self.map.get(&name.to_lowercase()).filter(|v| v.1 >= TRUST_AFTER && mb <= v.0 * SLACK).map(|v| v.0)
    }
}

/// From a series of (time, MB): did it climb at least MIN_RISE_MB and then stay flat for the
/// last 10 minutes? Returns the plateau size.
pub fn settled(v: &[(f64, f64)]) -> Option<f64> {
    let first = v.first()?.1;
    let cur = v.last()?.1;
    if cur - first < MIN_RISE_MB { return None; }
    let t_end = v.last()?.0;
    let tail: Vec<&(f64, f64)> = v.iter().filter(|p| t_end - p.0 <= 600.0).collect();
    if tail.len() < 5 || t_end - tail[0].0 < 540.0 { return None; }
    let (lo, hi) = tail.iter().fold((f64::MAX, f64::MIN), |a, p| (a.0.min(p.1), a.1.max(p.1)));
    let span_h = (t_end - tail[0].0) / 3600.0;
    ((hi - lo) / span_h < FLAT_MB_H).then_some(cur)
}

#[cfg(test)]
mod t {
    use super::*;

    #[test]
    fn learns_a_model_load_after_two_climbs() {
        let mut l = Loads::default();
        assert_eq!(l.known("python.exe", 25_000.0), None);
        l.learn("python.exe", 25_100.0);
        assert_eq!(l.known("python.exe", 25_000.0), None, "one climb is not enough");
        l.learn("Python.exe", 24_900.0);
        assert_eq!(l.known("python.exe", 25_000.0), Some(25_100.0));
        assert_eq!(l.known("python.exe", 40_000.0), None, "growing past it is still a leak");
        l.learn("python.exe", 40_000.0);
        assert_eq!(l.known("python.exe", 40_000.0), None, "a new bigger size has to be seen twice");
    }

    #[test]
    fn settled_needs_a_climb_then_ten_flat_minutes() {
        let climb: Vec<(f64, f64)> = (0..20).map(|i| (i as f64 * 60.0, 1_000.0 + i as f64 * 1_300.0)).collect();
        assert_eq!(settled(&climb), None, "still climbing");
        let mut v = climb.clone();
        let top = v.last().unwrap().1;
        v.extend((20..32).map(|i| (i as f64 * 60.0, top + (i % 2) as f64 * 5.0)));
        assert!(settled(&v).is_some());
        let flat: Vec<(f64, f64)> = (0..30).map(|i| (i as f64 * 60.0, 500.0)).collect();
        assert_eq!(settled(&flat), None, "never climbed");
    }
}
