//! 30 days of history. The live logs stay small (fixes.jsonl, learn.jsonl roll over to .old at a
//! few hundred KB); before a .old file is replaced, it is kept in `logs\` under its date, so a
//! month of what snifrig did and whether it helped stays on disk to analyze. Older than 30 days,
//! or past 200 MB in total, the oldest go first.
use std::path::Path;

pub const DIR: &str = "logs";
pub const DAYS: f64 = 30.0;
pub const MAX_BYTES: u64 = 200 << 20;
/// summary.tsv in logs\: date, log, what (kind:program), status, count. Never pruned; a year is a few MB.
pub const SUMMARY: &str = "summary.tsv";

/// Pure: one line per day, log, what and status, with how many entries the log held for it.
pub fn summarize(log: &str, text: &str) -> String {
    let mut m: std::collections::BTreeMap<(String, String, String), u32> = Default::default();
    for l in text.lines() {
        let Some(t) = crate::json::num_field(l, "unix") else { continue };
        let what = crate::json::str_field(l, "key").map(|k| k.split('#').next().unwrap_or("").to_string())
            .or_else(|| Some(format!("{}:{}", crate::json::str_field(l, "kind")?, crate::json::str_field(l, "name")?))).unwrap_or_default();
        let status = crate::json::str_field(l, "status").or_else(|| crate::json::str_field(l, "action")).unwrap_or_default();
        let d = (t as i64).div_euclid(86400);
        *m.entry((day(d), what, status)).or_default() += 1;
    }
    m.into_iter().map(|((d, w, s), c)| format!("{}	{}	{}	{}	{}
", d, log, w, s, c)).collect()
}

/// Days since 1970 as YYYY-MM-DD (UTC).
fn day(days: i64) -> String {
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let dd = doy - (153 * mp + 2) / 5 + 1;
    let mm = if mp < 10 { mp + 3 } else { mp - 9 };
    format!("{:04}-{:02}-{:02}", yoe + era * 400 + i64::from(mm <= 2), mm, dd)
}

/// Roll `live` over to `<live>.old`, keeping the previous .old in logs\ first.
pub fn roll(dir: &Path, live: &Path) {
    let name = live.file_name().and_then(|n| n.to_str()).unwrap_or("log").to_string();
    let old = dir.join(format!("{}.old", name));
    if old.exists() {
        let logs = dir.join(DIR);
        let _ = std::fs::create_dir_all(&logs);
        let stem = name.trim_end_matches(".jsonl");
        // Keep a small day-by-day count of what the log held: it outlives the archives.
        let sum = summarize(stem, &std::fs::read_to_string(&old).unwrap_or_default());
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(logs.join(SUMMARY)) {
            use std::io::Write;
            let _ = f.write_all(sum.as_bytes());
        }
        let _ = std::fs::rename(&old, logs.join(format!("{}-{:.0}.jsonl", stem, crate::now_unix())));
        prune(&logs, crate::now_unix());
    }
    let _ = std::fs::rename(live, &old);
}

/// Drop archives older than 30 days, then the oldest until the folder is under 200 MB.
pub fn prune(logs: &Path, now: f64) {
    let mut v: Vec<(f64, u64, std::path::PathBuf)> = std::fs::read_dir(logs).map(|d| d.flatten().filter_map(|e| {
        let m = e.metadata().ok()?;
        let t = m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs_f64();
        (e.file_name() != SUMMARY).then_some((t, m.len(), e.path()))
    }).collect()).unwrap_or_default();
    v.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut total: u64 = v.iter().map(|x| x.1).sum();
    for (t, len, p) in v {
        if now - t > DAYS * 86400.0 || total > MAX_BYTES {
            if std::fs::remove_file(&p).is_ok() { total = total.saturating_sub(len); }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keeps_the_previous_old_file() {
        let d = std::env::temp_dir().join(format!("snif-arch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let live = d.join("fixes.jsonl");
        std::fs::write(&live, "a\n").unwrap();
        roll(&d, &live);
        std::fs::write(&live, "b\n").unwrap();
        roll(&d, &live);
        assert_eq!(std::fs::read_to_string(d.join("fixes.jsonl.old")).unwrap(), "b\n");
        let kept: Vec<_> = std::fs::read_dir(d.join(DIR)).unwrap().flatten().filter(|e| e.file_name() != SUMMARY).collect();
        assert_eq!(kept.len(), 1);
        assert_eq!(std::fs::read_to_string(kept[0].path()).unwrap(), "a\n");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn summary_counts_per_day() {
        let t = "{\"unix\":1796083786,\"key\":\"rule:git.exe#1\",\"status\":\"done\"}
{\"unix\":1796083790,\"key\":\"rule:git.exe#2\",\"status\":\"done\"}
{\"id\":1,\"unix\":1796041224,\"kind\":\"governor\",\"action\":\"demote\",\"name\":\"llama-server.exe\"}
";
        let s = summarize("fixes", t);
        assert!(s.contains("2026-12-01	fixes	rule:git.exe	done	2
"), "{}", s);
        assert!(s.contains("2026-11-30	fixes	governor:llama-server.exe	demote	1
"), "{}", s);
    }
}
