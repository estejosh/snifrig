//! Presence probes, shared by the free monitor (machine state file) and the fixer (`#[path]` include,
//! so there is one copy). Input idle time, full-screen game/video, microphone in use (a call).
//! Nothing here opens a window or takes focus.

/// Away = no keyboard or mouse input for this long, and no full-screen app, and no call.
pub const AWAY_SECS: f64 = 600.0;

/// The one presence rule: (present, reason). Reason is input | fullscreen | call | away.
/// A game idling in the background is neither full screen nor a call, so it does not count.
pub fn presence(idle_secs: f64, fullscreen: bool, call: bool) -> (bool, &'static str) {
    if idle_secs < AWAY_SECS { (true, "input") }
    else if fullscreen { (true, "fullscreen") }
    else if call { (true, "call") }
    else { (false, "away") }
}

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

    #[link(name = "shell32", kind = "raw-dylib")]
    extern "system" { fn SHQueryUserNotificationState(state: *mut i32) -> i32; }
    #[link(name = "user32", kind = "raw-dylib")]
    extern "system" { fn GetLastInputInfo(lii: *mut [u32; 2]) -> i32; }
    #[link(name = "kernel32", kind = "raw-dylib")]
    extern "system" { fn GetTickCount64() -> u64; }

    /// Seconds since your last mouse or key input.
    pub fn idle_secs() -> f64 {
        let mut lii = [8u32, 0u32];
        unsafe {
            if GetLastInputInfo(&mut lii) == 0 { return 0.0; }
            let now = (GetTickCount64() & 0xFFFF_FFFF) as u32;
            now.wrapping_sub(lii[1]) as f64 / 1000.0
        }
    }

    /// True while a Direct3D app runs exclusive full screen (QUNS_RUNNING_D3D_FULL_SCREEN), or a
    /// borderless full-screen window is in front.
    pub fn fullscreen_d3d() -> bool {
        let mut st = 0i32;
        if unsafe { SHQueryUserNotificationState(&mut st) } != 0 { return false; }
        // 3 = exclusive full screen; 2 = busy: a borderless full-screen game shows up this way too,
        // so check that the window in front really covers its whole monitor.
        st == 3 || (st == 2 && front_covers_monitor())
    }

    fn front_covers_monitor() -> bool {
        use windows_sys::Win32::Foundation::RECT;
        use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST};
        use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowRect;
        unsafe {
            let h = GetForegroundWindow();
            if h.is_null() { return false; }
            let mut r: RECT = std::mem::zeroed();
            if GetWindowRect(h, &mut r) == 0 { return false; }
            let m = MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST);
            let mut mi: MONITORINFO = std::mem::zeroed();
            mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(m, &mut mi) == 0 { return false; }
            let s = mi.rcMonitor;
            r.left <= s.left && r.top <= s.top && r.right >= s.right && r.bottom >= s.bottom
        }
    }

    /// A call is in progress: some app has the microphone open right now. Windows records this per
    /// app under the privacy "ConsentStore": LastUsedTimeStart set and LastUsedTimeStop 0 = in use.
    /// An app that crashed with the mic open leaves Stop at 0 for good (Clubdeck did, in 2023), so a
    /// start older than a day does not count.
    pub fn mic_in_use() -> bool { app_in_use("microphone") }

    /// A camera is open right now (the same record as the microphone, under "webcam"): a video meeting.
    pub fn camera_in_use() -> bool { app_in_use("webcam") }

    fn app_in_use(device: &str) -> bool {
        let base = format!(r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\{}", device);
        let unix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        scan(&base, true, (unix.saturating_sub(86400) + 11_644_473_600) * 10_000_000)
    }

    fn scan(path: &str, recurse: bool, newer: u64) -> bool {
        use windows_sys::Win32::System::Registry::*;
        let w = |s: &str| -> Vec<u16> { s.encode_utf16().chain(Some(0)).collect() };
        unsafe {
            let mut h: HKEY = std::ptr::null_mut();
            if RegOpenKeyExW(HKEY_CURRENT_USER, w(path).as_ptr(), 0, KEY_READ, &mut h) != 0 { return false; }
            let q = |name: &str| -> u64 {
                let (mut v, mut sz) = (0u64, 8u32);
                if RegGetValueW(h, std::ptr::null(), w(name).as_ptr(), 0x40 /* RRF_RT_REG_QWORD */, std::ptr::null_mut(), &mut v as *mut u64 as *mut _, &mut sz) == 0 { v } else { 0 }
            };
            let mut found = q("LastUsedTimeStart") >= newer && q("LastUsedTimeStop") == 0;
            let mut i = 0u32;
            while !found {
                let mut name = [0u16; 512];
                let mut len = name.len() as u32;
                if RegEnumKeyExW(h, i, name.as_mut_ptr(), &mut len, std::ptr::null(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()) != 0 { break; }
                i += 1;
                let sub = String::from_utf16_lossy(&name[..len as usize]);
                if recurse && sub == "NonPackaged" { found = scan(&format!("{}\\{}", path, sub), false, newer); }
                else if sub != "NonPackaged" { found = scan(&format!("{}\\{}", path, sub), false, newer); }
            }
            RegCloseKey(h);
            found
        }
    }

    /// How long the app in front takes to answer a do-nothing window message, in ms (1000 = hung or
    /// timed out, 0 = no window). Sends WM_NULL: nothing is shown, nothing takes focus.
    pub fn app_ping_ms() -> f64 {
        use windows_sys::Win32::UI::WindowsAndMessaging::SendMessageTimeoutW;
        unsafe {
            let h = GetForegroundWindow();
            if h.is_null() { return 0.0; }
            let t = std::time::Instant::now();
            let mut res = 0usize;
            let ok = SendMessageTimeoutW(h, 0, 0, 0, 2 /* SMTO_ABORTIFHUNG */, 1000, &mut res);
            if ok == 0 { 1000.0 } else { t.elapsed().as_secs_f64() * 1000.0 }
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    /// Seconds since your last input, from the login session's idle hint (GNOME, KDE and most
    /// desktops set it). 0 when unknown, which reads as "you are here": the careful answer.
    pub fn idle_secs() -> f64 {
        use std::sync::Mutex;
        static CACHE: Mutex<(f64, f64)> = Mutex::new((0.0, 0.0));
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
        if let Ok(c) = CACHE.lock() { if now - c.0 < 10.0 { return c.1; } }
        let v = std::process::Command::new("loginctl").args(["show-session", "auto", "-p", "IdleHint", "-p", "IdleSinceHint"]).output().ok()
            .and_then(|o| {
                let s = String::from_utf8_lossy(&o.stdout).to_string();
                let idle = s.lines().any(|l| l.trim() == "IdleHint=yes");
                let since: f64 = s.lines().find_map(|l| l.strip_prefix("IdleSinceHint=")?.trim().parse().ok())?;
                Some(if idle && since > 0.0 { (now - since / 1e6).max(0.0) } else { 0.0 })
            }).unwrap_or(0.0);
        if let Ok(mut c) = CACHE.lock() { *c = (now, v); }
        v
    }
    /// Full-screen detection comes with the desktop support: later step.
    pub fn fullscreen_d3d() -> bool { false }
    /// A capture stream is running on any sound card (ALSA reports it; PulseAudio and PipeWire sit on top).
    pub fn mic_in_use() -> bool {
        let Ok(cards) = std::fs::read_dir("/proc/asound") else { return false };
        cards.flatten().filter(|c| c.file_name().to_string_lossy().starts_with("card")).any(|c| {
            std::fs::read_dir(c.path()).map(|d| d.flatten().filter(|p| p.file_name().to_string_lossy().ends_with('c')).any(|p| {
                std::fs::read_dir(p.path()).map(|s| s.flatten().any(|s| std::fs::read_to_string(s.path().join("status")).map_or(false, |t| t.contains("RUNNING")))).unwrap_or(false)
            })).unwrap_or(false)
        })
    }
    pub fn app_ping_ms() -> f64 { 0.0 }
    /// No camera check on Linux yet: a video call still counts through its microphone.
    pub fn camera_in_use() -> bool { false }
}

pub use imp::*;
