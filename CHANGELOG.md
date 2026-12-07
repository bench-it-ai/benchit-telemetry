# Changelog

## Unreleased

- Windows port of the core library, daemon, API and CLI (x86_64 and ARM64). The collector reads
  CPU, memory, swap, disk, network, battery, filesystem and top-process figures through Win32
  calls (`winsys` module), and `panel`, `current`, `history`, `run` and the API behave as on Linux.
  Temperatures, fans, RAPL package power, NPUs and AMD GPU sysfs data are not available there and
  stay `null`. Linux behavior is unchanged: the Windows code is behind `cfg(windows)`, and
  `libc` is now a Unix-only dependency.
- `contrib/install.ps1`: per-user install with a logon scheduled task, no administrator rights.
- CI: a Windows job (x64 test run, ARM64 build).
- The panel text labels the root filesystem `C:` instead of `/` when the snapshot came from Windows.

## 0.0.2 (2026-12-06)

- Fix: `/api/v1/gpus`, `/nvme` and `/npus` returned only the oldest part of a long window on
  machines with more than one GPU, drive or NPU. The automatic `step` budgeted one row per
  timestamp, but these tables have one row per device, so the row limit was hit halfway through
  the window. The step now accounts for the number of devices (and bucket alignment), so the whole
  window fits in `limit` rows. `truncated` is now exact (it was `true` when exactly `limit` rows
  came back).
- Fix: closing a mark by name is a single `UPDATE … RETURNING`, so two clients closing the same
  mark cannot both be told they closed it.
- Fix: the NVMe SMART-log ioctl passes its command struct mutably (the kernel writes the result
  back into it); its 72-byte size is now checked at compile time.
- Fix: a failed sample insert no longer loses the interval's averages; the interval baseline and
  the GPU/package power accumulators reset only after a row is stored.
- Security: panel feeds (`latest.json`, `current.json`, `--panel-json` targets) are written
  through a randomly named `O_EXCL` 0600 temp file and renamed into place, so a planted file or
  symlink in a shared directory is never followed. The panel's pid file is written the same way.
- Security: new databases are created 0600 from the start (and a missing parent directory 0700),
  instead of being made private after creation. `export_to_dir` creates its file with
  `create_new` and mode 0600 and never overwrites (`-2`, `-3`, ... on a clash).
- Lease pids of 0 or above `i32::MAX` no longer count as alive (they would have signaled a process
  group). The legacy `fast-until` file is honored for at most an hour after it was written.
- Faster queries: read-only opens remember databases that already passed the schema check, summary
  p95 uses selection instead of a full sort, per-GPU summary statistics come from one query, and
  `Store::export_json` streams rows instead of building the whole array in memory.
- `contrib/install.sh` escapes the data directory before putting it into the unit files.
- `ForecastHour.ts` is documented as `now + k hours` (it is not clock-aligned).
- Fixed the `repository` URL in `Cargo.toml`.

- Taskbar indicator on GNOME. `contrib/install.sh` installs the binaries and user units, starts
  them with the graphical session, and installs or enables the AppIndicator extension at user
  level (it prints the dnf/apt command when it cannot). The indicator was running but had no
  host: stock GNOME draws no tray items, so the top bar showed nothing. The panel now tracks
  the host (`watcher_online`/`watcher_offline`) and refuses **Hide panel** while there is none.
- CI runs shellcheck on `contrib/install.sh`.
- Energy, cost and forecast. `GET /api/v1/energy` gives kWh and cost for the last 24h, 7d and 30d,
  integrated from the stored `est_total_w` samples with gaps skipped, each with a coverage
  percentage and a note when the data covers less than the window (30d is limited by retention).
  It also gives a 24 hour forecast: an hourly profile of the last 7 days blended 70/30 with the
  last 6 hours, with fallbacks for thin history. `GET`/`PUT /api/v1/settings` read and save the
  cost per kWh (default 0.60, stored in `meta`). The panel has an energy section (windows,
  forecast chart, method line) and a cost box in its menu.
- Fix: schema migration is now idempotent. A database already marked v3 by an earlier partial
  build (only `samples.nvme_temp_c`, no `cpu_pkg_src` or `npu_*` columns, no `nvme_samples` or
  `npu_samples`) broke inserts and made `/nvme` and `/npus` return 500. Every writer open now
  checks all tables, indexes and columns (read-only fast path when complete), adds what is
  missing, rebuilds `samples_wide` and then writes the version markers. Inserts name their
  columns. Read-only opens of an incomplete schema return 503, not 500.
- Fix: AMD APU detection. Strix Point (Radeon 880M/890M) has no `mem_info_vram_vendor` file, so
  its iGPU was treated as discrete and its 53 W socket reading was shown as GPU power. A GPU is
  integrated if the VRAM vendor is `unknown`, or the PCI ID is a known APU, or an AMD CPU has a
  small carve-out and no `pp_dpm_pcie`. A named memory maker always means discrete.
- Change: `amdgpu-socket` package power is no longer refused when an NVIDIA GPU is present (the
  Ryzen + RTX laptops), and it picks the single integrated device even next to a discrete AMD
  card.
- Change: integrated GPUs no longer count toward `gpu_total_w` (an iGPU's hwmon power is socket
  power). `est_total_w` is CPU package plus discrete GPUs, also when the package power comes
  from RAPL. The iGPU row keeps its own `power_w`, shown as "socket power" in the panel.
- Copy pass over docs, panel labels, doc comments and CLI text: US spelling throughout
  (utilization, labeled, honored, behavior, signaling, summarize, license, defense), typos
  fixed, filler and em dashes removed. The CPU readout in the panel is now labeled "util" (it
  shows utilization, not load), "LA" is "LOAD AVG", and the NPU placeholder reads "no
  utilization counters". Chart titles in the PDF report are shorter. Fixed the unclosed `<n>`
  in the `benchit-panel --range` help so `cargo doc -D warnings` passes. No JSON, CSV or API keys
  were renamed (they already used `util`, `pct` and `busy`), so no aliases were needed.
- NVMe temperatures per drive: `nvme_temp_c` in `samples`, per-drive rows in the new
  `nvme_samples` table, `GET /api/v1/nvme`, an `nvme` panel section and tooltip lines. Source is
  the hwmon `nvme` composite and sensors, with a SMART-log ioctl fallback that needs root and is
  skipped without it.
- NPU statistics: Intel `intel_vpu` (busy % from `npu_busy_time_us`, clock, max clock, memory)
  and AMD `amdxdna` (name, firmware, power state, clock only if debugfs is readable). New
  `npu_samples` table, `GET /api/v1/npus` and an `npu` panel section that shows only real fields.
- AMD GPUs through `amdgpu` sysfs and hwmon (temperature, busy %, VRAM, clocks, power, cap, fan),
  including APU iGPUs such as the Radeon 890M. New `gpu_samples.vendor` and `integrated`.
- CPU package power without root. If RAPL is unreadable, fall back to `amd_energy` or `zenergy`,
  then `zenpower`, then the APU socket power from the integrated GPU's hwmon. `cpu.pkg_src`
  (`cpu_pkg_src`) names the source. `est_total_w` and the panel total use whatever is available,
  never count an APU's iGPU twice, and are hidden only when nothing is.
- Database schema v3 (additive: new nullable columns and tables; old rows stay readable).
  `--no-gpu` now also skips the AMD sysfs reader.

- Panel taskbar indicator (StatusNotifierItem via `ksni`): label shows live CPU and GPU
  temperatures (`CPU 62° GPU 55°/48°`), left-click shows/hides the panel, and its menu mirrors
  the panel menu. GNOME needs the AppIndicator extension (see README). `--no-tray` disables it.
- Fix: a hidden panel could not be shown again. eframe stops calling `App::ui` for a hidden
  window, and the `--show` signal was only handled there; signals, taskbar commands, exports and
  the feed now run in `App::logic`, which keeps ticking while hidden. Hide now always leaves the
  indicator to restore it, and hidden is never persisted. New `benchit-panel --hide`.
- cargo-deny: allow the Unlicense (ksni) and ignore the zbus 5 "merged into zbus 6"
  unmaintained notices (RUSTSEC-2026-0370/0371/0372).
- Panel right-click menu: Compact (as before), Hide panel (`benchit-panel --show` restores it),
  Copy stats to the clipboard, Export CSV / JSON and PDF report over 1h/24h/7d/30d, Quit.
  Exports hold the live snapshot plus the stored history, are written in the background to
  `~/benchit-reports/` (`$BENCHIT_REPORTS_DIR`), and their path is shown in the panel and as a
  desktop notification. The PDF is generated in pure Rust (`printpdf`, built-in fonts).
- `benchit-panel --export csv|json|pdf [--range 24h] [--out-dir DIR]` writes the same files
  headless; `--snapshot ... --menu` renders the menu.
- core: `Store::open_in_memory`, `Collector::has_pkg_power`.
- The daemon's unreadable-RAPL warning is only logged when no package counter is readable (an
  unreadable `intel-rapl-mmio:0` next to a readable `intel-rapl:0` no longer triggers it).
- The daemon logs which RAPL `energy_uj` counters it cannot read at startup, so an empty
  `pkg_w` (`n/a` in the panel) explains itself; new `collect::unreadable_rapl_zones`.
- README: new "CPU package power" section with a udev rule (survives module reloads), notes that
  AMD Zen exposes package power through `intel-rapl:0`.

## 0.0.1 (2026-11-26)

First public release.

- Logger daemon with a rolling 30-day SQLite history, a local HTTP JSON API, a CLI for
  summaries, exports and benchmark windows (`run`, marks), and panel feeds for conky and the
  native desktop panel.
- Native `benchit-panel` (egui, X11/XWayland) that stays above other windows and on every
  workspace (EWMH `_NET_WM_STATE_ABOVE` and `STICKY` applied after map).
- GPU metrics through NVML, with `nvidia-smi` as the fallback.
- History export as CSV or JSON (`Store::export_csv`, `Store::export_json`, `export_to_dir`
  writing under `<data-dir>/exports/`).
- Shared panel preferences (`~/.config/benchit-telemetry/panel.toml`, migrated from
  `~/.config/benchit-panel.json`); `benchit-telemetry panel` text output follows the configured
  temperature unit (°C or °F).
- Fixes from the independent pre-release review are listed below.

## Pre-release: panel visibility
- The panel now sends `_NET_WM_STATE_ABOVE` and `_NET_WM_STATE_STICKY` as EWMH ClientMessages
  after it is mapped. `with_always_on_top()` alone is ignored by GNOME/XWayland, so the window
  was on screen but hidden behind maximized apps (and only on the workspace where it started).

## Pre-release: after the independent review
Fixes for every blocker and major finding (and most minors) of the review of the first commit:
- `run` survives SIGINT/SIGTERM/SIGHUP (forwarded to the command), always closes its mark and
  removes its lease, uses short per-process leases (`fast-until.d/<pid>`, 30 s) instead of a
  7-day file, exits 128+signal (126/127 for start failures), and warns when no daemon is running.
- API: `Host`/`Origin` allow-list (DNS rebinding), limits capped at 50 000 with automatic
  bucketing, 4 concurrent queries, 10 s request budget, 16 KiB bodies, typed status codes (404/409
  for marks, 503 for a missing database), no paths in errors, `/api/v1` paths, `/health` goes 503
  when stale or starting.
- Storage: rows hold averages over the whole interval, GPU power/util are averaged over the ticks;
  energy no longer spans gaps, is labeled `energy_est_wh` with `energy_sources` and `coverage_s`.
- GPU: NVML (feature `nvml`, default) with an `nvidia-smi` fallback, a field ladder for pre-R535
  drivers, exit-status check with exponential backoff, collection on its own thread with a
  timeout, runtime-suspended hybrid-laptop dGPUs are never woken.
- Time parsing: bare small numbers and non-finite values are rejected (no more Julian days);
  `Z`/offset timestamps tested. Schema version in `user_version`, migration and refusal of newer
  databases. Version was `0.1.0-dev` during this work; one documented data directory with automatic
  support for the old `~/telemetry`; a dead collector thread stops the daemon and turns `/health`
  to 503; redundant `homepage` manifest keys removed.
- Also: monotonic scheduling (clock steps), tick validation, 0700/0600 files, daemon `flock`,
  private per-process temp files, `serve` cleans up, RAPL wrap without a known range skips the
  sample, 32-bit `io_ticks` wrap, battery/AC aggregation, `df`-style used %, Intel `temp2`,
  periodic sensor re-discovery, top-process scan every 10 s (`--no-top-process`), CSV formula
  injection guard, marks kept past retention, `mark_end` only closes open marks, indexed mark
  lookup, flag names `WARN_MEM_LOW`/`WARN_BATTERY_LOW`, conflicting CLI window flags, CI hardening
  (pinned actions, `cargo doc`, `cargo deny`, MSRV tests), SECURITY.md/CONTRIBUTING.md.

## Pre-release: before the review
- Collector: CPU util/clock/temps (k10temp, coretemp, vendor WMI), RAPL package/psys power,
  memory/swap/page-fault rates, disk and network throughput, filesystem usage, fans, battery,
  top process, NVIDIA GPUs via `nvidia-smi`.
- SQLite store (schema v1) with 30-day retention, incremental vacuum, benchmark marks.
- `daemon`, `serve`, `current`, `panel`, `status`, `history`, `gpus`, `summary`, `export`,
  `mark`, `marks`, `run`, `fields` subcommands.
- HTTP JSON API (axum).
- contrib: systemd user units, conky config, native egui desktop panel (benchit-panel).
