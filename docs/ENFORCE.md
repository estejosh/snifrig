# Enforcing Ferryman's grants (fixer/src/enforce.rs)

Ferryman decides who gets CPU and memory; snifrig enforces it on the machine and watches Josh's apps too.
Runs in the `snifrig-fix` loop (not in dry-run, not when the fixer is off). Every cap, lift and notice is one line in `enforce.log` (next to the other snifrig files) and in the activity ledger, with the reason.

## What it reads
`grants.jsonl` in the snifrig folder, one flat object per line (written from `ferry machine status`; reread every 30 ticks):

    {"reserve_cpu_pct":25,"reserve_mem_mb":16384}
    {"name":"cargo.exe","pid":1234,"cpu_pct":30,"mem_mb":8192}

`pid` is optional (then every process with that name is a root). `cpu_pct` is a share of the whole machine. The grant covers the root and everything it started. Reserve defaults to 25% / 16 GB when the file does not say.

## What it does
1. **Reserve first.** Grants share what is left after the reserve, in file order; a grant that would reach into it is cut down. Josh's reserve is never handed to fleet jobs.
2. **Granted job over its grant AND the machine slowing** (input lag, CPU at 90%+, under 4 GB free, commit 90%+) for two checks in a row: the tree is capped. CPU: job-object hard cap on Windows, `cpu.max` cgroup on Linux. Memory: working-set limit on Windows, `memory.high` on Linux. It slows down; nothing is killed. The tree's grant is split between its processes by what each uses; children that appear later are caught on the next check.
3. **Heavy process with no grant** (only when `grants.jsonl` exists; until Ferryman writes it, nothing counts as ungranted) (25% of the machine's CPU or 6 GB, three checks, not a window, not started from a window such as Josh's terminal, not protected, not a game): flagged once through `ferry notify send` (level `act`), and, while the machine is slowing, held to the background share (10% CPU).
4. **Lift:** 20 seconds after the slowdown ends (and the cap has been held 20 seconds) every cap is lifted; the log says so.
5. **Josh's apps** count in the picture. When the machine slows, the one app using the most (20% CPU or 4 GB or more, all its processes together) is named in one notice an hour: "Brave is using 6.3 GB of memory, and the PC is slowing (only 2.0 GB of memory is free)." If it is in the background, not a game and normal priority, its priority drops to below-normal; it comes back when the slowdown ends or when Josh switches to it. Josh's apps are never memory-capped, closed or killed, and nothing is done to a game or while a game is running.

## Not done yet
- Page faults are not one of the slowdown measures yet (input lag, CPU load, free memory and commit are).
- Linux caps need `/sys/fs/cgroup/snifrig` delegated to snifrig (cgroup v2); the Linux fixer loop does not call the enforcer yet.
- Priorities lowered on Josh's apps are held in memory; if snifrig stops while one is lowered, it stays lowered until the app restarts.
- `grants.jsonl` is read as a file; when `ferry machine status` exists, a one-line job writes its output there.

## Tests
`cargo test -p snifrig-fix enforce` — reserve clamp, cap then lift with the log, no cap while the machine is fine, no-grant flag once, a background app named once and eased then restored, game untouched, and a real Windows process capped and lifted.
