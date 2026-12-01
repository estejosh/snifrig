//! Memory easing while you are at the keyboard. A background program holding a lot of RAM (an
//! AI app with its models loaded, like ComfyUI) gets a low memory priority while you use the PC,
//! so when RAM runs short Windows moves its pages out first and keeps yours. Nothing is capped or
//! freed by force, so the program never runs out of memory; it only waits a little longer when
//! it touches pages that were moved out. When you step away it gets its normal priority back.

/// Programs holding at least this much private memory count as big.
pub const BIG_BYTES: u64 = 8 << 30;
/// You count as at the keyboard if you touched it within this many seconds.
pub const ACTIVE_SECS: f64 = 300.0;
/// Windows memory priority: 2 = low, 5 = normal.
pub const LOW: u32 = 2;
pub const NORMAL: u32 = 5;

/// Pure: the pids to ease now. Never the app in front, never an app you said to keep fast.
pub fn pick(procs: &[(u32, &str, u64)], fg_pid: u32, active: bool, keep: impl Fn(&str) -> bool) -> Vec<u32> {
    if !active { return Vec::new(); }
    procs.iter().filter(|(pid, name, private)| *pid != fg_pid && *private >= BIG_BYTES && !keep(name)).map(|p| p.0).collect()
}

#[cfg(test)]
mod t {
    use super::*;

    #[test]
    fn eases_big_background_programs_only_while_you_are_here() {
        let procs = [(1, "python.exe", 25 << 30), (2, "claude.exe", 9 << 30), (3, "brave.exe", 1 << 30), (4, "game.exe", 12 << 30)];
        let keep = |n: &str| n == "claude.exe";
        assert_eq!(pick(&procs, 4, true, keep), vec![1], "not the app in front, not a kept app, not small ones");
        assert!(pick(&procs, 4, false, keep).is_empty(), "nothing while you are away");
    }
}
