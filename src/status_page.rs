//! A tiny read-only status page so snifrig can appear on the Ferryman dashboard's Apps page.
//! Bound to 127.0.0.1 only: nothing leaves this machine, and nothing else can reach it.
//! It serves three paths straight from snifrig's data folder (status.json, pending.json):
//!   /                            a small status page
//!   /ferryman/status             {"state","summary","needs_you"} JSON, answered in well under 2 s
//!   /.well-known/ferryman-app.json  the manifest (the repo-root ferryman-app.json, embedded)
//! It answers only requests whose Host is 127.0.0.1:<port> or localhost:<port> (403 otherwise),
//! so a web page cannot read it through DNS rebinding, and no route shows process or fix names:
//! the page and the status carry a state, one plain sentence and a count.
//! The monitor starts this in a background thread while it runs; it adds one blocked thread
//! and handles each request inline, so it never trips the monitor's own self-guard.
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Default loopback port the dashboard can reach the page on. Override with --port or SNIFRIG_PORT.
pub const PORT: u16 = 8979;

const MANIFEST: &str = include_str!("../ferryman-app.json");

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn read(dir: &Path, f: &str) -> String {
    std::fs::read_to_string(dir.join(f)).unwrap_or_default()
}

/// The first string value of `"key":"..."`, or "".
fn json_str(s: &str, key: &str) -> String {
    let pat = format!("\"{}\":\"", key);
    match s.find(&pat) {
        Some(i) => s[i + pat.len()..].split('"').next().unwrap_or("").to_string(),
        None => String::new(),
    }
}

/// The first number value of `"key":123`, or 0.
fn json_num(s: &str, key: &str) -> u64 {
    let pat = format!("\"{}\":", key);
    match s.find(&pat) {
        Some(i) => s[i + pat.len()..].chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse().unwrap_or(0),
        None => 0,
    }
}

fn pending_count(s: &str) -> usize {
    s.matches("\"id\":").count()
}

fn esc(s: &str) -> String {
    let mut o = String::new();
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o
}

fn hesc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

struct Assessment {
    state: &'static str,
    summary: String,
    needs_you: usize,
}

/// One look at the machine, in the shape the dashboard asks for: a state, one plain sentence,
/// and how many things wait on the person. Counts and plain words only -- no secrets, no names.
fn assess(dir: &Path) -> Assessment {
    let st = read(dir, "status.json");
    let unix = json_num(&st, "unix") as f64;
    let live = unix > 0.0 && now() - unix < 180.0;
    let needs_you = pending_count(&read(dir, "pending.json"));
    if !live {
        return Assessment { state: "down", summary: "Snifrig is not running.".into(), needs_you };
    }
    let severity = json_num(&st, "severity");
    let level = json_str(&st, "level");
    let slow = severity >= 1 || level == "alert";
    // The dashboard status is unauthenticated; headlines can contain process names.
    let head = "PC is running slowly";
    let fixes = format!("{} change{} waiting for your OK", needs_you, if needs_you == 1 { "" } else { "s" });
    let (state, summary) = if needs_you > 0 {
        let s = if slow { format!("{}; {}.", head, fixes) } else { format!("PC is fine; {}.", fixes) };
        ("warn", s)
    } else if slow {
        ("warn", format!("{}.", head))
    } else {
        ("ok", "PC is fine.".into())
    };
    Assessment { state, summary, needs_you }
}

fn status_json(dir: &Path) -> String {
    let a = assess(dir);
    format!("{{\"state\":\"{}\",\"summary\":\"{}\",\"needs_you\":{}}}", a.state, esc(&a.summary), a.needs_you)
}

fn page(dir: &Path) -> String {
    let a = assess(dir);
    let state_label = match a.state { "ok" => "Fine", "warn" => "Needs attention", _ => "Not running" };
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><title>snifrig</title>\
<style>body{{margin:0;background:#111317;color:#e4e7eb;font:15px/1.5 system-ui,\"Segoe UI\",sans-serif}}.wrap{{max-width:640px;margin:0 auto;padding:40px 24px}}h1{{font-size:22px;margin:0 0 4px}}.sub{{color:#8a93a0;margin:0 0 24px}}.card{{background:#1c2026;border:1px solid #2c323a;border-radius:10px;padding:16px 20px;margin:16px 0}}.state{{display:inline-block;padding:2px 10px;border-radius:10px;font-size:13px}}.ok{{background:#2a4a3a;color:#4cc38a}}.warn{{background:#4a3f22;color:#e6be50}}.down{{background:#4a2525;color:#e5534b}}.muted{{color:#8a93a0}}</style></head>\
<body><div class=\"wrap\"><h1>snifrig</h1><p class=\"sub\">Keeps your PC fast without closing what you use.</p>\
<div class=\"card\"><span class=\"state {}\">{}</span><p>{}</p></div>\
<p class=\"muted\">Open the snifrig window (Start menu &rarr; snifrig) to see what is slow and to approve or dismiss changes.</p></div></body></html>",
        a.state, state_label, hesc(&a.summary)
    )
}

/// Start the status page on 127.0.0.1:<port>. Returns false if the port is already taken
/// (another snifrig is already serving it). Runs until the monitor exits.
pub fn start(dir: PathBuf, port: u16) -> bool {
    let Ok(listener) = TcpListener::bind(("127.0.0.1", port)) else { return false };
    std::thread::Builder::new().name("snifrig-status".into()).spawn(move || serve(listener, &dir, port)).is_ok()
}

/// True only for a Host header naming this loopback port. Anything else (a rebound
/// domain, a missing Host) is refused, so only local clients that ask for us by address get in.
fn host_ok(req: &str, port: u16) -> bool {
    let host = req.lines().skip(1).take_while(|l| !l.is_empty()).find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case("host").then(|| v.trim().to_ascii_lowercase())
    });
    matches!(host, Some(h) if h == format!("127.0.0.1:{}", port) || h == format!("localhost:{}", port))
}

fn serve(listener: TcpListener, dir: &Path, port: u16) {
    for conn in listener.incoming() {
        let Ok(mut stream) = conn else { continue };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
        let _ = handle(&mut stream, dir, port);
    }
}

fn handle(stream: &mut TcpStream, dir: &Path, port: u16) -> std::io::Result<()> {
    let mut buf = [0u8; 2048];
    let n = stream.read(&mut buf)?;
    let req = String::from_utf8_lossy(&buf[..n]);
    let (status, ctype, body) = respond(&req, dir, port);
    let head = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n",
        status, ctype, body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body.as_bytes())?;
    stream.flush()
}

fn respond(req: &str, dir: &Path, port: u16) -> (&'static str, &'static str, String) {
    if !host_ok(req, port) {
        return ("403 Forbidden", "text/plain; charset=utf-8", "forbidden\n".into());
    }
    let path = req.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("/");
    match path {
        "/ferryman/status" => ("200 OK", "application/json; charset=utf-8", status_json(dir)),
        "/.well-known/ferryman-app.json" => ("200 OK", "application/json; charset=utf-8", MANIFEST.to_string()),
        "/" | "/index.html" => ("200 OK", "text/html; charset=utf-8", page(dir)),
        _ => ("404 Not Found", "text/plain; charset=utf-8", "not found\n".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, f: &str, body: &str) {
        std::fs::write(dir.join(f), body).unwrap();
    }

    #[test]
    fn assesses_ok_down_pending() {
        let tmp = std::env::temp_dir().join(format!("snifrig-status-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        // Nothing there yet: not live.
        let a = assess(&tmp);
        assert_eq!(a.state, "down");
        assert_eq!(a.needs_you, 0);

        // Fresh, calm status: ok.
        write(&tmp, "status.json", &format!("{{\"unix\":{:.0},\"level\":\"ok\",\"severity\":0,\"headline\":\"Running smoothly.\",\"causes\":[]}}", now()));
        let a = assess(&tmp);
        assert_eq!(a.state, "ok");
        assert_eq!(a.summary, "PC is fine.");

        // One pending fix: warn with a count.
        write(&tmp, "pending.json", "{\"items\":[{\"id\":\"1\",\"name\":\"bigapp.exe\",\"action\":\"trim\",\"why\":\"\",\"msg\":\"\"}]}");
        let a = assess(&tmp);
        assert_eq!(a.state, "warn");
        assert_eq!(a.needs_you, 1);
        assert!(a.summary.contains("1 change waiting for your OK"), "summary: {}", a.summary);

        // The JSON status endpoint shape.
        let j = status_json(&tmp);
        assert!(j.starts_with("{\"state\":\"warn\",\"summary\":\""), "{}", j);
        assert!(j.ends_with("\"needs_you\":1}"), "{}", j);

        // The manifest is well-formed and names the port.
        assert!(MANIFEST.contains("\"ferryman_app\": 1"));
        assert!(MANIFEST.contains("\"id\": \"snifrig-status\""));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn assesses_slow_and_stale() {
        let tmp = std::env::temp_dir().join(format!("snifrig-status-test2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        // Slow, with a process name in the headline: the summary must not carry it.
        write(&tmp, "status.json", &format!("{{\"unix\":{:.0},\"level\":\"alert\",\"severity\":2,\"headline\":\"secretapp.exe hogs CPU\",\"causes\":[\"secretapp.exe\"]}}", now()));
        let a = assess(&tmp);
        assert_eq!((a.state, a.summary.as_str()), ("warn", "PC is running slowly."));
        write(&tmp, "pending.json", "{\"items\":[{\"id\":\"1\",\"name\":\"a.exe\"},{\"id\":\"2\",\"name\":\"b.exe\"}]}");
        assert_eq!(assess(&tmp).summary, "PC is running slowly; 2 changes waiting for your OK.");
        // No names on any route.
        for path in ["/", "/ferryman/status"] {
            let (_, _, body) = respond(&format!("GET {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n", path, PORT), &tmp, PORT);
            for name in ["secretapp", "a.exe", "b.exe"] { assert!(!body.contains(name), "{} leaks {}", path, name); }
        }
        // A stale status (older than 3 minutes) is down, but still counts what waits.
        write(&tmp, "status.json", &format!("{{\"unix\":{:.0},\"level\":\"ok\",\"severity\":0}}", now() - 600.0));
        let a = assess(&tmp);
        assert_eq!((a.state, a.needs_you), ("down", 2));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn parsers() {
        let s = "{\"unix\":1700000000,\"level\":\"alert\",\"severity\":12,\"neg\":-3,\"empty\":\"\"}";
        assert_eq!(json_num(s, "unix"), 1700000000);
        assert_eq!(json_num(s, "severity"), 12);
        assert_eq!(json_num(s, "neg"), 0);
        assert_eq!(json_num(s, "missing"), 0);
        assert_eq!(json_num("", "unix"), 0);
        assert_eq!(json_str(s, "level"), "alert");
        assert_eq!(json_str(s, "empty"), "");
        assert_eq!(json_str(s, "missing"), "");
        assert_eq!(json_str("{\"level\":\"unterminated", "level"), "unterminated");
        assert_eq!(pending_count("{\"items\":[]}"), 0);
        assert_eq!(pending_count("{\"items\":[{\"id\":\"1\"},{\"id\":\"2\"}]}"), 2);
        assert_eq!(esc("a\"b\\c\n"), "a\\\"b\\\\c\\u000a");
        assert_eq!(hesc("<a href=\"x\">&</a>"), "&lt;a href=&quot;x&quot;&gt;&amp;&lt;/a&gt;");
    }

    #[test]
    fn host_check() {
        let req = |host: &str| format!("GET /ferryman/status HTTP/1.1\r\n{}User-Agent: t\r\n\r\n", host);
        assert!(host_ok(&req("Host: 127.0.0.1:8979\r\n"), 8979));
        assert!(host_ok(&req("host: LOCALHOST:8979\r\n"), 8979));
        assert!(!host_ok(&req("Host: evil.example:8979\r\n"), 8979));
        assert!(!host_ok(&req("Host: 127.0.0.1\r\n"), 8979));
        assert!(!host_ok(&req("Host: 127.0.0.1:8980\r\n"), 8979));
        assert!(!host_ok(&req(""), 8979));
        assert!(host_ok(&req("Host: localhost:9000\r\n"), 9000));
        let dir = std::env::temp_dir();
        assert_eq!(respond(&req("Host: rebind.example:8979\r\n"), &dir, 8979).0, "403 Forbidden");
        assert_eq!(respond(&req("Host: 127.0.0.1:8979\r\n"), &dir, 8979).0, "200 OK");
        assert_eq!(respond("GET /nope HTTP/1.1\r\nHost: localhost:8979\r\n\r\n", &dir, 8979).0, "404 Not Found");
    }
}
