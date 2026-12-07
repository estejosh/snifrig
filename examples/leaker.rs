//! Leaker programs for the test bench: make one real leak on a TEST PC so you can see whether
//! snifrig catches it. Everything it holds is freed when it exits (after --minutes, or Ctrl+C).
//!   cargo run --release --example leaker -- handles|memory|spawn|rotate|toke [minutes] [rate]
//! Default rates match the bench: handles 3000/h, memory 400 MB/h, spawn 300/min,
//! rotate 300/min (three different children in turn, 100/min each), toke 36000 tokens/h
//! (about 40 MB/h of the Toke kernel pool tag; Windows only).
use std::time::{Duration, Instant};

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    if a.first().map(String::as_str) == Some("child") { return; }
    let kind = a.first().map(String::as_str).unwrap_or("");
    let minutes: f64 = a.get(1).and_then(|x| x.parse().ok()).unwrap_or(30.0);
    let (per_sec, what) = match kind {
        "handles" => (3000.0 / 3600.0, "file handles"),
        "memory" => (400.0 / 3600.0, "MB of private memory"),
        "spawn" => (300.0 / 60.0, "child processes (each exits at once)"),
        "rotate" => (300.0 / 60.0, "child processes, three programs in turn (each exits at once)"),
        "toke" => (36000.0 / 3600.0, "security tokens"),
        _ => { eprintln!("usage: leaker handles|memory|spawn|rotate|toke [minutes=30] [rate per second]"); std::process::exit(2) }
    };
    let per_sec: f64 = a.get(2).and_then(|x| x.parse().ok()).unwrap_or(per_sec);
    println!("leaking {:.2} {} per second for {} min, pid {}", per_sec, what, minutes, std::process::id());
    let exe = std::env::current_exe().expect("own path");
    let (start, mut done) = (Instant::now(), 0u64);
    let mut keep_files = Vec::new();
    let mut keep_mem: Vec<Vec<u8>> = Vec::new();
    let mut toke = Toke::default();
    while start.elapsed().as_secs_f64() < minutes * 60.0 {
        let due = (start.elapsed().as_secs_f64() * per_sec) as u64;
        while done < due {
            match kind {
                "handles" => keep_files.push(std::fs::File::open(&exe).expect("open")),
                // Touch every page so it is really private memory, not just reserved.
                "memory" => keep_mem.push(vec![1u8; 1 << 20]),
                "spawn" => { let _ = child(&exe).status(); }
                "rotate" => { let _ = rotate(done).status(); }
                _ => toke.leak(),
            }
            done += 1;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    println!("done: {} {}", done, what);
}

fn child(exe: &std::path::Path) -> std::process::Command {
    let mut c = std::process::Command::new(exe);
    c.arg("child");
    no_window(&mut c);
    c
}

/// The n-th start of the rotation: three different short-lived Windows programs in turn, so one
/// parent's churn is spread over three image names (none of them alone reaches the rate).
fn rotate(n: u64) -> std::process::Command {
    let mut c = match n % 3 {
        0 => { let mut c = std::process::Command::new("cmd"); c.args(["/c", "exit"]); c }
        1 => std::process::Command::new("hostname"),
        _ => std::process::Command::new("whoami"),
    };
    no_window(&mut c);
    c
}

fn no_window(c: &mut std::process::Command) {
    #[cfg(windows)]
    { use std::os::windows::process::CommandExt; c.creation_flags(0x0800_0000); } // CREATE_NO_WINDOW
    #[cfg(not(windows))]
    let _ = c;
}

/// Each duplicate of our own token is a new token object in the kernel's Toke pool, kept
/// alive by its handle until this process exits.
#[derive(Default)]
#[allow(dead_code)] // only read on Windows
struct Toke(Vec<isize>);
impl Toke {
    #[cfg(windows)]
    fn leak(&mut self) {
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::Security::{DuplicateTokenEx, SecurityImpersonation, TokenPrimary, TOKEN_DUPLICATE, TOKEN_QUERY};
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
        unsafe {
            let mut own: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_DUPLICATE | TOKEN_QUERY, &mut own) == 0 { return; }
            let mut dup: HANDLE = std::ptr::null_mut();
            if DuplicateTokenEx(own, TOKEN_QUERY, std::ptr::null(), SecurityImpersonation, TokenPrimary, &mut dup) != 0 { self.0.push(dup as isize); }
            self.0.push(own as isize);
        }
    }
    #[cfg(not(windows))]
    fn leak(&mut self) { eprintln!("toke is Windows only"); std::process::exit(2) }
}
