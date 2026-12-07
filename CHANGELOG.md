# Changelog

All notable changes to snifrig are listed here.

## License change

- Starting with v0.2.0, snifrig moved from UFL 3.4 Noncommercial to UFL 3.7.
- The monitor (everything outside `fixer/`) is licensed under UFL 3.7, Operational Scope: Unconditional. It is free for everyone, companies included.
- The fixer `snifrig-fix` is a paid Component (`LicenseRef-UFL-3.7-U.P-snifrig-fix`). It needs a key in every mode. See `PRICING.md`.
- Earlier releases and commits keep the license they were published under (UFL 3.4 Noncommercial).
- UFL 1C: projects move forward only.

## Unreleased

Everything on main since 0.4.0-beta.2, for 0.4.0-beta.3.

- FULL STOP: one click in the tray menu (top item) or Ctrl+Alt+Pause suspends every process tree Ferryman has granted (grants.jsonl `pid`s and live queue tickets), so CPU and GPU work stops within a second. Suspend, never kill. Release by the same click; 1 h and 2 h options; "and free the GPU" is recorded for Ferryman to act on. Works without the fixer licence. `snifrig full-stop on|off|status` does the same from a shell.
- Activity in the machine state file: call, meeting (a meeting app with the mic or camera open, or a Meet tab), game, video, creative, build, browsing, idle. A call or meeting sets `protect` and `can-i-start` refuses heavy work during it. Per-activity cost (CPU, RAM, VRAM) learned over 4 weeks from the presence log, minutes with Ferryman's own load left out.
- Feel meter learning: slow moments while a heavy job runs are logged with the job and the activity; `recent_impact` in the state file lists the last 24 h, most first.
- Away reserve test: `snifrig reserve-test` loads all but one core and fills RAM to 4 GB free for 60 s while sampling the feel meter. A pass writes `reserve.json`; `safe_reserve` in the state file then reads 1 core and 4096 MB. A failed or missing test keeps the full reserve (a quarter of the cores, 16 GB).
- Status page for the Ferryman dashboard: a read-only page on `127.0.0.1:8979` with `/ferryman/status` and `/.well-known/ferryman-app.json` (`ferryman-app.json` at the repo root; the installer writes it beside your data). It answers only requests addressed to `127.0.0.1:<port>` or `localhost:<port>` (403 otherwise, against DNS rebinding) and shows a state, one sentence and a count, never process or fix names. A taken port or an unwritable manifest no longer stops the monitor or the installer.
- Machine state file for Ferryman (presence, load, slowdowns, a 24 h away forecast) written by the free monitor; it flips to present within about 2 s of input. Peak mode in the fixer while you are away.
- Leak test bench: four leaks (handles, private memory, spawn loop, Toke kernel pool) and four normal-day loads (model load, rustc build, a game, WSL start) replayed through the monitor's own leak rule and scored caught / missed / false alert; runs in CI (`cargo run --example bench` prints the table). `examples/leaker.rs` makes the same leaks for real on a test PC. Baseline: 3 of 4 caught (spawn loop missed), 3 false alerts (build commit, WSL start).
- Kernel pool leak alerts name the owning driver in plain words ("Kernel memory tagged Toke is growing 40 MB/hour. Owner: ntoskrnl.exe (security tokens)."). A built-in table of common tags; a tag it does not know is looked up once, when the alert fires, by scanning the driver files in System32\drivers (3 s cap, best effort, marked unconfirmed), and otherwise says "Owner not known".
- Leak rule: an alert now needs 30 minutes of sustained growth (every third of the window growing, the last not levelling off), so a climb that settles (WSL start, a build) is no longer called a leak; a process spawn rate held at 120/min or more for an hour is reported as spawn churn. Bench: 4 of 4 caught, 0 false alerts (leaks are reported after about 30 min instead of 9; a spawn storm after an hour).
- Spawn churn is charged to its owner: each new process counts toward its nearest ancestor that has lived 10 minutes (a shell, a build tool, an IDE). Several children churning under one owner are one card naming the owner, its top three children and the combined rate, not one card per child. Bench: 5 of 5 caught (adds a parent that rotates three children), 0 false alerts (adds a 40-minute build burst).
- Model loads: an AI app that climbs to the size of its models and levels off is learned after two such climbs and no longer called a leak. Growing past that size is still reported.
- Memory easing (fixer, auto mode): big background programs get a low memory priority while you are at the keyboard, and their normal one back when you step away.
- Pop-up guard: dialogs, file pickers and windows your own app opened are left alone; a window you already used is never snapped back. The OK window's buttons are no longer covered by its drag handle.
- Logs: rule hits on short-lived programs are logged once an hour with a count; a day-by-day `logs\summary.tsv` outlives the 30-day archives.
- Program review: needed, in use, game, probably not needed, not sure yet. Commit 5958af1 repeats the message of 750095d by mistake: it adds stale build output cleanup (`build-cleanup.txt`), not a second program review.
- Cards say what a program is, who starts it, and the numbers.
- Heavy-work line: `snifrig can-i-start`, `run` and `queue`.
- Whole-system guard: crash guard, drive health, disk, space, network and GPU guards, watchdogs. Low disk space is warned about earlier, once per drive.
- Field reports go to the report webhook; rule requests work from any session; 30 days of logs.
- Impact compares like with like (at the PC vs away) and reports worse as worse.
- Linux: the core monitor builds and is tested on Linux in CI.
- Enforcer: caps the CPU and memory of fleet jobs that exceed what Ferryman granted while the PC slows (and lifts the cap after), holds ungranted heavy processes to the background share, keeps Josh's reserve out of every grant, and names the app that is slowing the PC. See `docs/ENFORCE.md`.
- Build tools (cargo, rustc, git, link, ...) are reported, never offered for ending.
- A rule that is refused (never-touch list) is logged once per run instead of every few seconds.

## 0.4.0-beta.2 - 2026-10-26 (public beta)

The installer is still not code-signed. Report problems to helpmeagent@agentmail.to.

- Install from your AI app: the Claude Desktop extension (`snifrig.mcpb`) now carries snifrig. Ask Claude to install snifrig; setup opens in its own window and you accept the license there yourself.
- Drivers: `snifrig drivers` (free) lists devices with problems, the driver updates manufacturers publish for your exact hardware, and other driver updaters on the PC. snifrig fix installs them while you are away, one at a time after a restore point, and puts the old driver back if a device has problems or the PC feels slower afterwards.
- Scheduler: your scheduled tasks run under snifrig with no windows, at convenient times; uninstall offers to hand them back to Windows.
- Pop-up guard: apps and tasks that take the screen from you are put back behind what you were doing (with your OK).
- Game mode (full, windowed, background), a sniffer during play, and real frame times (opt-in).
- Impact: a verifiable "how much faster" figure from short random holdout tests, asked first.
- Cleanup: junk scan (free) and cleaning with 7-day undo (fix); duplicate AI models checked by SHA-256 before linking; WSL and Docker disks shrunk while you are away.
- Security: helpers that need administrator rights run from C:\Program Files\snifrig, where other programs cannot replace them.

## 0.4.0-beta.1 - 2026-10-20 (public beta)

This is a beta. The installer is not code-signed yet. Report problems to helpmeagent@agentmail.to.

- snifrig app: a window for everything (see below), a welcome screen, license code and acceptance in the app.
- One-file installer `snifrig-setup.exe` with an uninstall entry in Settings > Apps.
- Feel meter: times the app in front, scheduling lag and real input (timestamps only, never keys). It gates the governor and grades every fix.
- Which app feels slow, and why: every window on a screen is pinged against its own usual answer time.
- Quick fix: every busy background app eased at once, held 2 minutes.
- Learning: fixes you approve that help become automatic. An undo or a no sends them back to asking. Priority eases are now judged by how the PC felt afterwards, not by total CPU, so they can earn trust. Several cards approved in one go count as one yes.
- Never steals focus from a game. Questions wait while a full-screen app or game is in front. Borderless games count as games.
- "I use this, keep it fast" button (rule `keep=yes`).
- Learns heavy loads (WSL, hidden full-screen games). Never restarts dwm while a game runs.
- The fixer saves what it eased and undoes leftovers after a crash. Crash log, and the tray restarts the fixer if it stops.
- Monitor: looks inside WSL, detects pileups of identical processes that never exit.
- Never ends apps in use. snifrig eases; ending or restarting asks first.
- snifrig-mcp server for AI clients. Alerts to Telegram via n8n (recipe in `integrations/n8n`).
- snifrig app: a real window for everything. Overview (live CPU, memory, GPU and graphics memory, what slows the PC, apps eased in the background with Put back, fixes waiting for your OK with Approve and Dismiss, busiest apps with Make a rule), Governor settings with sliders and a live CPU chart, App rules editor (pick a running app, priority, efficiency, disk and memory priority, core picker, CPU limit, copies, governor and game options, suggestions), Performance mode (power plan, games snifrig knows), Activity log with filters and a 24 h memory chart, Report, Settings (fixer mode, license, local brain, data folder). Opens from the tray (double-click or Open snifrig) and the Start menu. Runs only while open.

## 0.3.0 - 2026-10-11

- Governor (fixer): eases the biggest background CPU users within seconds when the PC is pegged, in three steps (efficiency mode, below normal, idle), never the app in front, and puts them back stepwise when calm. Every change is explained, logged and undoable from the tray.
- Governor settings: `fix-governor.txt` (busy and calm thresholds, minimum per-app CPU, steps per second, deepest level), re-read on save.
- Rules (fixer): `fix-rules.txt` per-app priority, efficiency mode, I/O and memory priority, affinity, hard CPU cap, instance limits, `background=yes`. New keys `governor=exempt|on`, `max_level=0-3`, `game=yes|no`. Priority and affinity are re-applied if an app resets them.
- Performance mode (fixer): when a game is in front, switch to a fast power plan, ease background apps sooner and never ease the game; restore the plan when it exits (crash-safe).
- Learning (fixer): fix outcomes scored after 3 minutes, protection for apps you keep undoing, hour-of-week baselines with an "unusual for this hour" note, optional local OpenJev brain for program classification (`snifrig-fix brain NAME`).
- `snifrig report` (free): what slowed this PC down over N days and what snifrig fix did or would have done.
- Slowdown evidence no longer blames Windows for efficiency mode that snifrig fix applied on purpose.
- Tray: shows performance mode in the tooltip and Governor menu.

## 0.2.0 — 2026-10-07

- Windows slowdown evidence: `snifrig slowdown` summarizes evidence of Windows slowing this PC over the last 24 hours.
- Notice Screen (UFL Section 2D): the tray shows one short Notice at startup (max 8 s, once per login, closes on click or Esc, never takes focus). Interactive command-line reports end with one Notice line. It cannot be turned off, and nothing is sent anywhere.
- Fixer (`snifrig-fix`, paid Component): reads the monitor's alerts and acts on the process behind them. Modes off, dry-run, ask and auto. Every mode needs a valid key; there is no trial and no free dry-run. See `fixer/README.md`.
- Fixer keys: offline Ed25519-signed files, valid for 30 days, tied to the paid period, optionally bound to one machine (`snifrig-fix machine-id`). Install with `snifrig-fix license install PATH`, accept with `snifrig-fix license accept`.
- Tray approvals: pending fixes appear in the right-click menu with Approve and Dismiss, plus a Fixer mode submenu.
- Install wiring: `snifrig install` also installs and starts `snifrig-fix.exe` when it is built next to the monitor, with its own login entry (`SnifrigFix`).
- Flyout: VRAM is shown as a bar, and the flyout scales for display DPI.

## 0.1.0

- Monitor: reads kernel tables directly (`NtQuerySystemInformation`). Tracks kernel pool by tag and growth per hour, handle counts and private memory per process (top 25), commit charge, free RAM, paged and non-paged pool, process and token creation rate, and free disk space.
- Alert rules: alerts say what is growing, how fast, and what usually causes it. Growth alerts need at least 5 minutes of history.
- Tray icon: green (ok), red (alert), gray (monitor not running). Right-click menu for the report, the alerts, the data folder, pause/resume, and quit.
- Login install: `snifrig install` and `snifrig uninstall` add and remove per-user login startup (HKCU Run entries). No admin rights, no service.
- Spawner attribution: when the process spawn rate spikes, a burst watch of about 5 seconds names the parent processes creating them.
- Pause and resume: `snifrig pause [MIN]` (default 60 minutes) and `snifrig resume` stop fixing while monitoring continues. Also in the tray menu.
- Webhook: `snifrig webhook URL|off` posts alerts as JSON to a URL you set. Opt-in.
- Restart watchdog: the tray restarts the hidden monitor if it died unexpectedly. Maximum 3 restarts per hour, and never after you stopped it.
- Tray flyout: left-click shows CPU, RAM, GPU and VRAM with the top three consumers of each. Collected only while the flyout opens, using Windows per-process GPU counters.
- Footprint self-check: the monitor exits if it breaks its own budget (working set over 48 MB, handle or thread growth, private memory growth over 8 MB, or CPU over 1%).
- License: UFL 3.4, Operational Scope Noncommercial. The first run asks for acceptance. `snifrig license accept` and `snifrig license statement` are available.
- Windows CI: GitHub Actions workflow builds the project on Windows.
