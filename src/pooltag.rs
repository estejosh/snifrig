//! Kernel pool tag -> owning driver, in plain words. The table is compiled in: no network, no
//! files, nothing resident until an alert asks. On Windows, a tag the table does not know gets a
//! best-effort scan of the driver files in System32\drivers, run once per tag (the answer is kept),
//! capped at a few seconds. A scan hit is only a clue: the card says so.

use std::io::Read;
#[cfg(windows)]
use std::collections::HashMap;
#[cfg(windows)]
use std::fs::{self, File};
#[cfg(windows)]
use std::sync::{Mutex, OnceLock};
#[cfg(windows)]
use std::path::PathBuf;
use std::time::Instant;

/// (tag, owning file, what it holds). Tags are the 4 bytes Windows writes; short ones are padded
/// with spaces ("Job " is three letters and a space).
pub const TABLE: &[(&str, &str, &str)] = &[
    ("Toke", "ntoskrnl.exe", "security tokens"),
    ("Thre", "ntoskrnl.exe", "thread objects"),
    ("Proc", "ntoskrnl.exe", "process objects"),
    ("Job ", "ntoskrnl.exe", "job objects"),
    ("File", "ntoskrnl.exe", "file objects"),
    ("Mm  ", "ntoskrnl.exe", "memory manager, mapped sections"),
    ("MmSt", "ntoskrnl.exe", "memory manager structures"),
    ("MmCa", "ntoskrnl.exe", "memory manager cache"),
    ("FMfn", "fltmgr.sys", "Filter Manager name cache"),
    ("FMfc", "fltmgr.sys", "Filter Manager context cache"),
    ("FMsl", "fltmgr.sys", "Filter Manager cache"),
    ("FMfl", "fltmgr.sys", "Filter Manager cache"),
    ("WCsc", "wcifs.sys", "Windows Container Isolation stream contexts"),
    ("WCri", "wcifs.sys", "Windows Container Isolation"),
    ("WCsn", "wcifs.sys", "Windows Container Isolation"),
    ("NtfF", "ntfs.sys", "NTFS metadata cache"),
    ("NtfC", "ntfs.sys", "NTFS metadata cache"),
    ("NtfR", "ntfs.sys", "NTFS metadata cache"),
    ("NtFs", "ntfs.sys", "NTFS"),
];

/// The 4-byte key for a tag: at most 4 ASCII characters, padded with spaces on the right.
fn pad(tag: &str) -> Option<String> {
    (!tag.is_empty() && tag.len() <= 4 && tag.is_ascii()).then(|| format!("{:<4}", tag))
}

/// Table row for a tag: (owning file, what it holds). Case-sensitive on purpose: "toke" is not "Toke".
pub fn lookup(tag: &str) -> Option<(&'static str, &'static str)> {
    let key = pad(tag)?;
    TABLE.iter().find(|r| r.0 == key).map(|r| (r.1, r.2))
}

/// The owner sentence. `scanned` is a driver file whose bytes contain the tag, from the scan.
pub fn owner_text(tag: &str, scanned: Option<&str>) -> String {
    match (lookup(tag), scanned) {
        (Some((file, what)), _) => format!("Owner: {} ({}).", file, what),
        (None, Some(file)) => format!("Owner not known. {} contains these bytes (unconfirmed).", file),
        (None, None) => "Owner not known.".to_string(),
    }
}

/// The first line of the kernel-pool card: what grows, how fast, and who owns it.
pub fn card_head(tag: &str, mb_per_hour: f64, owner: &str) -> String {
    format!("Kernel memory tagged {} is growing {:.0} MB/hour. {}", tag.trim_end(), mb_per_hour, owner)
}

/// Does the 4-byte needle occur in what `r` yields? Reads in chunks of `buf`, carrying the last
/// 3 bytes into the next read so a tag split across two reads still matches. Gives up at `deadline`.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn contains<R: Read>(mut r: R, needle: &[u8; 4], buf: &mut [u8], deadline: Instant) -> bool {
    let mut keep = 0;
    loop {
        if Instant::now() > deadline { return false; }
        let end = match r.read(&mut buf[keep..]) {
            Ok(0) | Err(_) => return false,
            Ok(n) => keep + n,
        };
        if buf[..end].windows(4).any(|w| w == needle) { return true; }
        keep = end.min(3);
        buf.copy_within(end - keep..end, 0);
    }
}

/// Scan the driver files for the tag's bytes. First hit wins; stops after 3 seconds.
#[cfg(windows)]
fn scan(key: &str) -> Option<String> {
    use std::time::Duration;
    let needle: [u8; 4] = key.as_bytes().try_into().ok()?;
    let root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut buf = vec![0u8; 64 << 10];
    for e in fs::read_dir(root.join("System32").join("drivers")).ok()?.flatten() {
        let p = e.path();
        if !p.extension().is_some_and(|x| x.eq_ignore_ascii_case("sys")) { continue; }
        if let Ok(f) = File::open(&p) {
            if contains(f, &needle, &mut buf, deadline) { return Some(e.file_name().to_string_lossy().into_owned()); }
        }
        if Instant::now() > deadline { break; }
    }
    None
}

/// The owner sentence for an alert. Table first; on Windows, an unknown tag is scanned once and
/// the answer (hit or miss) is cached, so a tag that keeps alerting is not scanned again.
#[cfg(windows)]
pub fn owner(tag: &str) -> String {
    if lookup(tag).is_some() { return owner_text(tag, None); }
    let Some(key) = pad(tag) else { return owner_text(tag, None) };
    static CACHE: OnceLock<Mutex<HashMap<String, Option<String>>>> = OnceLock::new();
    let mut c = CACHE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    let found = c.entry(key.clone()).or_insert_with(|| scan(&key)).clone();
    owner_text(tag, found.as_deref())
}

/// Elsewhere there is no driver folder to scan: table only.
#[cfg(not(windows))]
pub fn owner(tag: &str) -> String { owner_text(tag, None) }

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn far() -> Instant { Instant::now() + Duration::from_secs(60) }

    #[test]
    fn lookup_known_tag() {
        assert_eq!(lookup("Toke"), Some(("ntoskrnl.exe", "security tokens")));
        assert_eq!(lookup("FMfn").map(|r| r.0), Some("fltmgr.sys"));
    }

    #[test]
    fn lookup_unknown_tag_is_none() {
        assert_eq!(lookup("ZZZZ"), None);
        assert_eq!(lookup(""), None);
        assert_eq!(lookup("Tokens"), None); // longer than 4 is not a tag
    }

    #[test]
    fn lookup_is_case_sensitive() {
        assert_eq!(lookup("toke"), None);
        assert_eq!(lookup("TOKE"), None);
    }

    #[test]
    fn lookup_pads_short_tags_with_spaces() {
        assert_eq!(lookup("Job"), lookup("Job "));
        assert_eq!(lookup("Job").map(|r| r.0), Some("ntoskrnl.exe"));
        assert_eq!(lookup("Mm"), lookup("Mm  "));
        assert!(lookup("Mm").is_some());
    }

    #[test]
    fn table_rows_are_four_bytes_and_unique() {
        let mut keys: Vec<&str> = TABLE.iter().map(|r| r.0).collect();
        assert!(TABLE.iter().all(|r| r.0.len() == 4));
        keys.sort();
        keys.dedup();
        assert_eq!(keys.len(), TABLE.len());
    }

    #[test]
    fn owner_text_known_scanned_and_unknown() {
        assert_eq!(owner_text("Toke", None), "Owner: ntoskrnl.exe (security tokens).");
        assert_eq!(owner_text("Toke", Some("x.sys")), "Owner: ntoskrnl.exe (security tokens).");
        assert_eq!(owner_text("ZZZZ", Some("foo.sys")), "Owner not known. foo.sys contains these bytes (unconfirmed).");
        assert_eq!(owner_text("ZZZZ", None), "Owner not known.");
    }

    #[test]
    fn card_head_reads_plainly() {
        let head = card_head("Toke", 40.0, &owner_text("Toke", None));
        assert_eq!(head, "Kernel memory tagged Toke is growing 40 MB/hour. Owner: ntoskrnl.exe (security tokens).");
        assert_eq!(card_head("Job ", 12.4, "Owner not known."), "Kernel memory tagged Job is growing 12 MB/hour. Owner not known.");
    }

    #[test]
    fn contains_finds_tag_split_across_reads() {
        let mut buf = [0u8; 6];
        // "Toke" straddles the first 6-byte read and the next one.
        assert!(contains(&b"abcdeToke"[..], b"Toke", &mut buf, far()));
        assert!(!contains(&b"abcdeToxe"[..], b"Toke", &mut buf, far()));
        assert!(contains(&b"Toke"[..], b"Toke", &mut [0u8; 4], far()));
    }

    #[test]
    fn contains_gives_up_after_deadline() {
        let past = Instant::now() - Duration::from_secs(1);
        assert!(!contains(&b"Toke"[..], b"Toke", &mut [0u8; 8], past));
    }
}
