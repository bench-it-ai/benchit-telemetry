# benchit-telemetry

Telemetry for benchmarking on Linux GPU workstations, with a Windows port of the logger, API and
CLI (see [Windows](#windows)). A logger daemon keeps a 30-day SQLite
history and serves an HTTP JSON API. A CLI covers summaries, exports and benchmark windows, and
panel feeds drive desktop widgets (conky and the native panel).

Status: **0.0.2**. The API and CLI may still change in 0.x. See `CHANGELOG.md`.

## What it records

| Area | Source | Metrics |
|---|---|---|
| CPU | `/proc/stat`, cpufreq, `/proc/loadavg`, hwmon (`k10temp`, `coretemp`, vendor WMI) | utilization, avg clock, load, Tctl/package temp, CCD or hottest-core temps |
| CPU power | RAPL powercap (`package-0`, `psys`); non-root fallbacks `amd_energy`, `zenpower`, APU socket power from `amdgpu` | package and platform watts, with the source in `cpu.pkg_src` (see [CPU package power](#cpu-package-power)) |
| Memory | `/proc/meminfo`, `/proc/vmstat` | used %, available, swap used, major faults/s, swap in/out per s |
| Disk | `/proc/diskstats`, `statvfs` | read/write MB/s and busy % of physical disks; `/` and `$HOME` usage |
| Network | `/proc/net/dev` | RX/TX MB/s of physical NICs |
| NVIDIA GPUs | NVML (default feature `nvml`), falling back to `nvidia-smi --query-gpu` | temp, board power and limit, util, VRAM, SM/memory clocks, fan, P-state, clock-event (throttle) reasons |
| AMD GPUs | `amdgpu` sysfs/hwmon (no libraries, no root): discrete cards and APU iGPUs such as the Radeon 890M | temp (edge), power, power cap, util (`gpu_busy_percent`), VRAM used/total, sclk/mclk, fan % |
| NVMe | hwmon `nvme` (Composite + `Sensor N`); SMART log ioctl as a root-only fallback | per-drive composite and sensor temperatures, `nvme_temp_c` (hottest composite) |
| NPUs | `/sys/class/accel`: Intel `intel_vpu`, AMD `amdxdna` | see [NVMe, NPU and AMD GPU sources](#nvme-npu-and-amd-gpu-sources) |
| Other | hwmon, power_supply, `/proc` | fan RPMs, battery %, battery W, AC state, largest process, uptime, warning flags |

## Install

```sh
cargo install --git https://github.com/bench-it-ai/benchit-telemetry- benchit-telemetry
# or from a checkout
cargo build --release && install -Dm755 target/release/benchit-telemetry ~/.local/bin/benchit-telemetry

install -Dm644 contrib/systemd/benchit-telemetry.service ~/.config/systemd/user/benchit-telemetry.service
systemctl --user daemon-reload
systemctl --user enable --now benchit-telemetry
loginctl enable-linger "$USER"     # optional: keep logging without an active login
```

Or do it all, panel and taskbar indicator included, with one script (no sudo, safe to re-run):

```sh
contrib/install.sh                 # builds if needed, installs binaries and user units, starts both
contrib/install.sh --data-dir ~/telemetry   # keep an older data directory (an existing unit's is kept anyway)
```

It copies the binaries to `~/.local/bin` (previous ones as `*.prev`), installs the panel unit
(previous one as `*.bak`; the logger unit is only installed when missing, so local flags survive),
starts them with the graphical session, and on GNOME checks the AppIndicator extension: enabled
already, or installed but not yet loaded by the running shell, or missing, in which case it is
downloaded for your Shell version from extensions.gnome.org and enabled at user level. GNOME on
Wayland loads extensions only at login, so log out and in once after the first install. Skip
the extension with `--no-extension`. Without it the script prints the package command instead
(`sudo dnf install gnome-shell-extension-appindicator`, or the `apt` equivalent).

Requirements: Linux, a C compiler (SQLite is bundled), an NVIDIA driver for GPU metrics (optional:
NVML, `libnvidia-ml.so.1`, is loaded at run time, and `nvidia-smi` is the fallback; build with
`--no-default-features` to drop the NVML crate). Minimum Rust is 1.89 for the library, daemon
and CLI; the native panel needs 1.95.

**Hybrid laptops:** a dGPU whose PCI `power/runtime_status` is `suspended` is never queried, so
benchmarking power is not distorted by the logger waking it; it is reported with `pstate = "D3"`
and no readings.

### CPU package power

No root is needed to run the logger, but RAPL energy counters (`energy_uj`) are root-only
(`0400`) on Linux 5.10 and later (CVE-2020-8694), so `pkg_w`/`cpu_pkg_w` stay empty (`n/a` in the
panel, "gpus only" totals) until an administrator relaxes them. The daemon logs which counters it
could not read at startup (`journalctl --user -u benchit-telemetry`). This applies to AMD Zen too:
`intel_rapl_msr` exposes the Ryzen/EPYC package counter as `intel-rapl:0` (`package-0`).

Making the counters world-readable exposes them to all local users, which has known
side-channel implications; only do this on machines you trust every user of. A udev rule
survives reboots and module reloads (preferred):

```sh
sudo tee /etc/udev/rules.d/99-benchit-rapl.rules >/dev/null <<'RULE'
SUBSYSTEM=="powercap", ACTION=="add|change", RUN+="/bin/sh -c 'chmod a+r /sys%p/energy_uj 2>/dev/null || true'"
RULE
sudo udevadm control --reload
sudo udevadm trigger --subsystem-match=powercap --action=change
```

Alternatively, a tmpfiles.d entry (one line per zone, check `/sys/class/powercap/*/name`):

```sh
echo 'z /sys/class/powercap/intel-rapl:0/energy_uj 0444 - - -
z /sys/class/powercap/intel-rapl:1/energy_uj 0444 - - -' | sudo tee /etc/tmpfiles.d/benchit-rapl.conf
sudo systemd-tmpfiles --create /etc/tmpfiles.d/benchit-rapl.conf
```

The logger re-checks RAPL every 10 minutes, so no restart is needed after either change.

Without the udev rule, `pkg_w` comes from the first of these that works. The name is in
`cpu.pkg_src` (`cpu_pkg_src` in the database, `cpu_w_src` in the panel feed):

1. `powercap-rapl`: the RAPL `package` zone, if `energy_uj` is readable. Always preferred.
2. `amd_energy` (or `zenergy`): the hwmon `Esocket*` energy counter.
3. `zenpower`: the hwmon `SVI2_P_*` rails, core and SoC added.
4. `amdgpu-socket`: on an AMD APU, `power1_average` (or `power1_input`) of the integrated GPU.
   This is the whole socket: CPU cores, iGPU and SoC. It is used only if the CPU is AMD and
   exactly one `amdgpu` device is integrated. An NVIDIA dGPU does not block it (the APU reports
   its own socket; the NVIDIA card is on a separate rail). The panel labels it "apu socket
   power". An iGPU's reading is socket power, not board power, so integrated GPUs are left out of
   `gpu_total_w` and `est_total_w`. The iGPU row still shows its value, labeled "socket power".

   A GPU counts as integrated by these signals, first match wins: `mem_info_vram_vendor` names a
   memory maker (discrete); it is empty or `unknown` (integrated); the PCI device ID is a known
   APU (integrated; Strix Point has no `mem_info_vram_vendor` file at all); otherwise an AMD CPU,
   a VRAM carve-out of 4 GiB or less and no `pp_dpm_pcie` file. Anything else is discrete.

`est_total_w` (the panel's "power · est. total") is built from whatever is available, CPU
package power, GPU power or both. It is empty, and the panel block hidden, only when neither exists.

### NVMe, NPU and AMD GPU sources

Every source is optional. A host without one gets no rows and no log lines, and the panel hides
the section.

- **NVMe temperatures**: hwmon devices named `nvme`. `Composite` becomes `composite_c`; the other
  `temp*_input` files become `sensors`. Kernels built without `CONFIG_NVME_HWMON` expose nothing
  there. For those controllers the SMART / Health log is read with an admin ioctl on
  `/dev/nvmeN`, which normally needs root; without root it is skipped and not retried.
- **Intel NPU (`intel_vpu`)**: `npu_busy_time_us` (cumulative; busy % is the change over the
  sampling interval), `npu_current_frequency_mhz`, `npu_max_frequency_mhz`,
  `npu_memory_utilization` (bytes) and the runtime power state. There is no power sensor.
- **AMD NPU (`amdxdna`)**: sysfs has only `vbnv` (name), `fw_version` and the runtime power
  state. There is no utilization, clock or power attribute. If debugfs is readable (normally
  root only), the NPU clock comes from the active pair in `dpm_level`. Other fields stay empty.
- **AMD GPUs**: `sys/class/drm/card*/device` and its `amdgpu` hwmon (files listed in
  `amdgpu.rs`). Indices follow the NVIDIA GPUs.

## Windows

The logger, API and CLI (`benchit-telemetry-core` and `benchit-telemetry`) build and run on
Windows 10/11, x86_64 and ARM64. The native panel (`benchit-panel`) stays Linux-only, so build
with `-p benchit-telemetry` there. The readings come from Win32 calls that work for a standard
user; the JSON, the API, `panel` output and the `latest.json` feed have the same shape as on
Linux.

```powershell
cargo build --release -p benchit-telemetry
.\contrib\install.ps1            # per user, no administrator rights; starts at logon
.\contrib\install.ps1 -Uninstall # removes the task and the binary, keeps the data
```

`install.ps1` copies the exe to `%LOCALAPPDATA%\benchit-telemetry\bin` and registers a scheduled
task that starts the daemon at logon without a console window. The data directory is
`%LOCALAPPDATA%\benchit-telemetry` (or `%BENCHIT_TELEMETRY_DIR%` / `--dir`). Builds link the C
runtime statically (`.cargo/config.toml`), so no redistributable is needed.

| Area | Windows source |
|---|---|
| CPU | `GetSystemTimes` (utilization), `CallNtPowerInformation` (current clock), registry (model) |
| Memory, swap | `GlobalMemoryStatusEx`; page file size and use from the system page file list |
| Disk | per-volume performance counters (`IOCTL_DISK_PERFORMANCE` on each fixed volume); `GetDiskFreeSpaceExW` for usage of the system drive and `%USERPROFILE%` |
| Network | `GetIfTable2`, hardware adapters only (no loopback, VPN or virtual switches) |
| Battery | `GetSystemPowerStatus` and the battery state (charge, AC, watts) |
| Other | largest process by working set, uptime, host name |
| NVIDIA GPUs | NVML or `nvidia-smi`, as on Linux (not exercised in CI) |

Not reported on Windows: temperatures, fans, CPU package power (RAPL), NPUs, AMD GPU sysfs
data, load average and fault/swap rates. Those fields are `null`, as on a Linux machine without
the sensor. The system drive is reported as `root` (`DISK C:` in the panel text), `%USERPROFILE%`
as `home` when it is on another volume. `run` treats Ctrl-C, Ctrl-Break and a console close like
SIGINT/SIGTERM: the mark is closed and the lease removed before it exits.

## Files

Data directory (created `0700` on Unix; files `0600`), first match wins:

1. `$BENCHIT_TELEMETRY_DIR` / `--dir`;
2. `~/telemetry`, **only if it already contains `metrics.db`** and the standard directory does not
   (machines set up with the first layout keep their history without changes);
3. `$XDG_STATE_HOME/benchit-telemetry`, i.e. `~/.local/state/benchit-telemetry` (new installs).

(On Windows: `$BENCHIT_TELEMETRY_DIR` / `--dir`, else `%LOCALAPPDATA%\benchit-telemetry`.)

A daemon holds an `flock` (a `LockFileEx` lock on Windows) on `daemon.lock` there, so two daemons
cannot share a directory.

| File | Written | Content |
|---|---|---|
| `metrics.db` | every `--interval` (10 s) | SQLite history (WAL), pruned hourly to `--retain-days` (30) |
| `current.json` | every `--tick` (2 s) | latest native snapshot (`benchit-telemetry current`) |
| `latest.json` | every tick | flat panel feed for desktop widgets (also `--panel-json PATH`) |
| `fast-until.d/<pid>` | by `run` | 30-second leases refreshed while a `run` is alive; while any live one is unexpired, every tick is stored (the old single `fast-until` file is still honored) |
| `daemon.lock` | daemon | `flock` that stops a second daemon |
| `exports/` | `export` | CSV or JSON dumps of `samples_wide` for a chosen window (the panel menu writes to `~/benchit-reports/` instead) |

Storage rows are **interval averages**: CPU %, package/platform watts, fault rates and disk and
network throughput are averaged over the whole `--interval`, and GPU power and utilization over
the ticks within it (not just the last tick). In fast mode (a `run` is active) rows are per tick.

## CLI

```text
benchit-telemetry daemon [--tick 2] [--interval 10] [--retain-days 30] [--listen 127.0.0.1:9184]
                         [--panel-json PATH]... [--read-only] [--allow-host NAME]...
                         [--no-store] [--no-gpu] [--no-top-process]
benchit-telemetry serve  [--listen 127.0.0.1:9184] [--read-only] [--allow-host NAME]...  # API + live data, no storing
benchit-telemetry current [--pretty]                     # snapshot JSON
benchit-telemetry panel  [--format text|json|flat] [--width 44]
                         # text temperatures follow ~/.config/benchit-telemetry/panel.toml
benchit-telemetry status
benchit-telemetry summary [--since 30m | --from T --to T | --mark NAME] [--json]
benchit-telemetry history [--since 1h] [--fields cpu_util_pct,gpu_total_w] [--step 60] [--json]
benchit-telemetry gpus    [--since 1h] [--idx 0] [--step 60] [--json]
benchit-telemetry export  [--since 7d] [--out week.csv]
benchit-telemetry mark start|end NAME ;  benchit-telemetry marks
benchit-telemetry run NAME -- COMMAND [ARGS...]           # fast sampling + summary of the run
benchit-telemetry fields
```

Times (`--from`, `--to`, API `from`/`to`) accept:

* relative durations: `-15m`, `-90s`, `-7d`, `-90`; a unit without the minus (`2h`) also means
  "2 h ago";
* `now`;
* unix seconds, at least `1e8`. A bare small number such as `90` is rejected as ambiguous (write
  `-90s`), as are `inf`, `nan` and absurd values;
* local timestamps `2026-01-31 08:00[:SS]` (or with `T`); a trailing `Z` or `±HH:MM` makes the
  time absolute. A local time that does not exist (DST gap) is shifted forward by SQLite.

`--since` conflicts with `--from`, and `--mark` with all of them. The default window is 1 h for the
CLI and the API.

`run` forwards SIGINT/SIGTERM/SIGHUP sent to it to the command and survives them, so the mark is
always closed (with `exit_code` = the command's, or 128+signal, and a `note`) and its lease
removed. Exit codes: the command's, 128+N if it died from signal N, 127 not found, 126 not
executable. If no daemon is feeding the data directory it warns that nothing will be recorded
and does not wait.

Benchmark a tool:

```sh
benchit-telemetry run llama-bench -- ./llama-bench -m model.gguf
# or bracket anything yourself
benchit-telemetry mark start my-test; ./my-test; benchit-telemetry mark end my-test
benchit-telemetry summary --mark my-test
```

## HTTP API

Started with `daemon --listen ADDR` (`daemon` starts no API without `--listen`; `serve` always
does, on `127.0.0.1:9184` unless told otherwise).

**The API is unauthenticated and local-only; read [SECURITY.md](SECURITY.md).** It can show the
hostname, hardware, `$HOME` path, the largest process name and benchmark command lines. Requests
must carry a `Host` of `localhost`, `127.0.0.1`, `[::1]` or an `--allow-host` name (otherwise
421, which defeats DNS rebinding), a present `Origin` must be local (otherwise 403), no CORS
headers are sent, and POSTs need `Content-Type: application/json`.

Stable paths live under `/api/v1`; `/metrics/*` and `/marks*` remain as deprecated aliases
(`/metrics` is reserved for a future Prometheus exporter).

| Method | Path (under `/api/v1`) | Description |
|---|---|---|
| GET | `/health` (also served at `/health` without the prefix) | `200 ok`; `503` while `starting` or `stale` (newest sample older than 3 ticks, e.g. the collector died) |
| GET | `/current` | latest native snapshot |
| GET | `/panel` | latest flat panel JSON |
| GET | `/history?from=-1h&to=now&fields=a,b&step=60&limit=10000` | stored samples; `limit` is capped at 50 000 and a window with more rows is bucketed automatically (`auto_step`, `truncated` in the reply) |
| GET | `/gpus?from=-1h&idx=0&step=60` | stored per-GPU samples |
| GET | `/nvme?from=-1h&step=60` | stored per-drive NVMe temperatures (`composite_c`, `sensors_json`) |
| GET | `/npus?from=-1h&step=60` | stored NPU samples (`busy_pct`, `mhz`, `max_mhz`, `power_w`, `mem_used_mb`) |
| GET | `/summary?from=-15m` or `?mark=NAME` | min/avg/p95/max per metric, `energy_est_wh` (+ `energy_sources`, `coverage_s`), per-GPU stats |
| GET | `/energy` | energy and cost for the last 24h, 7d and 30d, and the 24 hour forecast (below) |
| GET | `/settings` | `{cost_per_kwh, default_cost_per_kwh}` |
| PUT | `/settings` `{"cost_per_kwh": 0.42}` | save the cost per kWh (0 to 100; 400 otherwise; 403 with `--read-only`) |
| GET | `/fields` | queryable field names |
| GET | `/marks?limit=50` | `{count, marks}` (the legacy `/marks` returns a bare array) |
| POST | `/marks` `{"name": "...", "cmd": "..."}` | start a mark (403 with `--read-only`) |
| POST | `/marks/end` `{"name": "..."}` or `{"id": 1, "exit_code": 0}` | end a mark: 404 unknown id/name, 409 already closed |

Errors are JSON `{"error": ...}` with real status codes: 400 bad input, 403, 404, 409, 421, 503
(no database, or too many concurrent queries; at most 4 run at once), 504 (10 s budget); internal
details and file paths are logged, never returned. Bodies over 16 KiB are rejected.

```sh
curl -s 'http://127.0.0.1:9184/api/v1/history?from=-10m&fields=cpu_util_pct,gpu_total_w&step=30'
```

**Energy is an estimate.** `energy_est_wh` integrates `est_total_w` (GPU board power plus CPU
package power when a package source is available; otherwise GPUs only. `energy_sources` says which) with the
trapezoid rule, and skips any gap longer than three sample intervals (daemon stopped, machine
suspended) instead of interpolating across it; `coverage_s` is the time actually integrated.
`platform_energy_est_wh` does the same for whole-platform `platform_w` where RAPL `psys` exists.

### Energy, cost and forecast

`GET /api/v1/energy` returns three trailing windows (`24h`, `7d`, `30d`), a forecast and the cost
per kWh used for every dollar figure (default `0.60`; change it with `PUT /api/v1/settings`, or
in the panel menu). The setting is stored in the database `meta` table (`cost_per_kwh`), so it
survives restarts and is shared by the API and the panel.

Each window has `kwh`, `cost`, `avg_w`, `covered_s`, `coverage_pct`, `data_from`, `partial` and a
plain-text `note`. The energy is the same trapezoid integral of `est_total_w` as `/summary`, with
the same gap rule: a span between two samples longer than three sample intervals is skipped, never
interpolated. `coverage_pct` is the share of the whole window that was integrated, so a window with
gaps, or one that starts before the data does, reports less energy and says so. The 30 day window
is limited by retention (`--retain-days`, default 30, pruned hourly) and by how long the logger has
run. `est_total_w` is CPU package power plus discrete GPU board power: it leaves out memory, fans,
drives and the display, so it is below what a wall meter reads.

The forecast covers the 24 hours after the request. For each hour it averages the same hour on the
last 7 days (an hour counts when at least half of it has samples), then blends 70% of that profile
with 30% of the last 6 hours' average. An hour with no history uses the 6 hour average, and with no
recent data either, the average of the last 7 days. With under a day of history the profile is
skipped and the 6 hour average is held flat; with under half an hour of data there is no forecast
(`kind: "none"`). `forecast.method` names the method in one line, `forecast.hours` has the per-hour
watts and kWh, and `forecast.note` flags thin history.

## Database schema (v3)

`samples`: one row per stored sample, primary key `(host, ts)`:

| column | unit | meaning |
|---|---|---|
| `ts` | unix s | sample time (`datetime(ts,'unixepoch','localtime')` for local time) |
| `host` | | short hostname |
| `cpu_temp_c`, `cpu_temp2_c`, `cpu_temp3_c` | °C | Tctl/package; CCD1 or hottest core; CCD2 |
| `cpu_util_pct`, `cpu_mhz`, `load1` | %, MHz | CPU utilization, average clock, 1-minute load average |
| `cpu_pkg_w`, `platform_w` | W | CPU package power (source in `cpu_pkg_src`); RAPL psys. NULL when unavailable |
| `gpu_total_w`, `est_total_w` | W | sum of discrete GPU board power (integrated GPUs excluded); that plus CPU package power |
| `mem_total_mb`, `mem_avail_mb`, `mem_used_pct`, `swap_used_mb` | MiB, % | |
| `majflt_s`, `swpin_s`, `swpout_s` | 1/s | |
| `root_used_gb`, `root_total_gb`, `root_used_pct`, `home_*` | GB, % | `home_*` NULL when `$HOME` is on `/` |
| `disk_read_mbs`, `disk_write_mbs`, `disk_busy_pct` | MB/s, % | physical disks |
| `net_rx_mbs`, `net_tx_mbs` | MB/s | physical NICs |
| `bat_pct`, `bat_w`, `ac_online` | %, W, 0/1 | laptops |
| `fans_json`, `top_proc`, `flags`, `uptime_s` | | `[{"name","rpm"}]`, `"<MiB>:<comm>"`, space-separated flags |
| `cpu_pkg_src` | | where `cpu_pkg_w` came from: `powercap-rapl`, `amd_energy`, `zenpower`, `amdgpu-socket` (v3) |
| `nvme_temp_c` | °C | hottest NVMe composite temperature (v3; NULL without NVMe hwmon) |
| `npu_busy_pct`, `npu_mhz` | %, MHz | busiest and fastest NPU (v3; NULL without a supported NPU) |

`gpu_samples`: primary key `(host, ts, idx)`: `name, temp_c, power_w, power_limit_w,
util_pct, vram_used_mb, vram_total_mb, sm_mhz, mem_mhz, fan_pct, pstate, clk_event_reasons`, and
(v3) `vendor` (`nvidia`/`amd`) and `integrated` (1 for an iGPU/APU).

`nvme_samples` (v3): primary key `(host, ts, idx)`: `name, model, composite_c, sensors_json,
source`. `npu_samples` (v3): primary key `(host, ts, idx)`: `driver, name, state, busy_pct, mhz,
max_mhz, power_w, mem_used_mb, fw_version`. Both stay empty on hosts without the hardware.

`marks`: `id, host, name, t_start, t_end, cmd, exit_code, note`.
`samples_wide`: view with `local_time`, all `samples` columns, and `gpu0_*` … `gpu3_*` columns.
`meta`: `schema_version`, `retain_days`, `sample_interval_s`, `cost_per_kwh` (set by the first `PUT /settings`).

The schema version is `PRAGMA user_version` (v1 = first release, v2 adds the `marks(name, id)`
index and the four-GPU view, v3 adds the NVMe/NPU tables and the nullable columns above; old rows
read as NULL there). A writer checks the schema on every open, whatever `user_version` says,
and creates any missing table, index or column and rebuilds the view in one transaction, so a
database left half-migrated by an earlier build is repaired in place. Inserts name their
columns. Read-only commands and the API answer 503 and tell you to start the daemon while the
schema is incomplete. A database written by a **newer** version is refused and left untouched. Marks are kept when
samples are pruned. Rows hold interval averages, with one-second timestamps.

Example: GPU behavior during a mark

```sql
SELECT g.idx, round(avg(g.power_w),1) AS avg_w, max(g.temp_c) AS max_c,
       round(avg(g.util_pct),1) AS avg_util, round(avg(g.sm_mhz)) AS avg_sm_mhz
FROM marks m JOIN gpu_samples g ON g.ts BETWEEN m.t_start AND m.t_end
WHERE m.name = 'llama-bench' GROUP BY g.idx;
```

## Desktop panels

* **conky**: `contrib/conky/benchit.conkyrc` runs `benchit-telemetry panel --width 44`; text
  lines are ellipsized to the width, never clipped.
* **Native panel** (`benchit-panel`, crate `benchit-telemetry-panel`, egui): an always-on-top,
  display-only window fed by the daemon's `current.json` (read through `benchit-telemetry-core`),
  with sparklines seeded from `metrics.db`. It sizes itself to its content, stays inside the
  monitor work area, and shows every GPU, storage/network and the recording status. Left-drag
  moves it, middle-click quits, and right-click opens a menu:
  * **Compact** toggles compact mode (remembered in `~/.config/benchit-panel.json`);
  * **Hide panel** hides the window to the taskbar indicator (below); clicking the indicator or
    its **Show panel** item brings it back, as do `benchit-panel --show` (it signals the pid in
    `$XDG_RUNTIME_DIR/benchit-panel.pid`; `--hide` is the reverse) and restarting
    `benchit-panel.service`. Hidden is never remembered: the panel always starts visible;
  * **Copy stats** puts the `benchit-telemetry panel` text view plus a timestamp on the clipboard;
  * **Export CSV / Export JSON / PDF report** for the last 1h, 24h, 7d or 30d, written in the
    background to `~/benchit-reports/` (`$BENCHIT_REPORTS_DIR` overrides) as
    `benchit-<host>-<range>-<UTC timestamp>.<ext>` (mode 0600, never overwritten). The saved path
    is shown at the bottom of the panel, logged, and sent as a desktop notification when
    `notify-send` exists. Every export holds the live snapshot and the stored history of the
    window: CSV has the `samples_wide` rows at full resolution with the live snapshot as the
    last row; JSON has `current`, `summary` (min/avg/p95/max, energy estimate), `history` and
    `gpu_history` (averaged into `history_step_s` buckets when the window would exceed 10 000
    rows); the PDF report (A4, built-in fonts, generated in Rust by `printpdf`) has the current
    snapshot, the summary tables per metric and GPU, and charts of power, temperature,
    utilization and memory;
  * **Cost per kWh** is a text box in the menu (default 0.60). **Set** (or Enter) saves it to the
    database, so the API and the panel agree. The panel's **energy** section shows kWh and cost
    for the last 24h, 7d and 30d with the data coverage, then the next-24-hour forecast with an
    hourly chart and the method in one line (see *Energy, cost and forecast*). It is hidden until
    there are power samples, and compact mode shows the three windows only. The figures are
    recomputed every two minutes on a background thread;
  * **Quit panel** closes the panel (the logger keeps running).

  **Taskbar indicator.** The panel also registers a StatusNotifierItem (the KDE/AppIndicator
  tray protocol, via the pure-Rust `ksni` crate over D-Bus) whose label is the live temperature,
  e.g. `CPU 62° GPU 55°/48°` (one value per GPU, `telemetry stale` when the feed is over 60 s
  old), with a per-GPU tooltip. Left-click shows/hides the panel; its menu mirrors the panel
  menu (Show/Hide panel, Compact, Copy stats, the exports, Quit). It runs as long as the panel
  service does (`--no-tray` turns it off). Stock GNOME Shell has no tray: `contrib/install.sh`
  installs and enables the "AppIndicator and KStatusNotifierItem Support" extension
  (`appindicatorsupport@rgcjonas.gmail.com`; or the EPEL package
  `gnome-shell-extension-appindicator`), then log out and back in once. The item registers
  itself as soon as a host appears. Until then **Hide panel** from the menu is refused (the panel
  stays visible and says why), since nothing could bring it back; `benchit-panel --hide` still
  works. KDE Plasma and most other desktops show it without anything extra. Check registration with
  `busctl --user get-property org.kde.StatusNotifierWatcher /StatusNotifierWatcher
  org.kde.StatusNotifierWatcher RegisteredStatusNotifierItems`.

  The same files can be written without a window: `benchit-panel --export csv|json|pdf
  [--range 24h] [--out-dir DIR]` prints the path. `benchit-panel --snapshot out.png [--compact]
  [--menu]` renders one frame (optionally with the menu open) to a PNG.
  It stays above other windows and on every workspace (EWMH always-on-top and sticky, applied after mapping, because GNOME ignores the pre-map hint). It runs on X11 (XWayland under GNOME, because Wayland clients cannot position windows) and
  uses Mesa software GL so it never touches a benchmark GPU (`BENCHIT_PANEL_GPU=1` to opt out).
  Needs only runtime libraries that desktops already have (libX11, libGL/libEGL, libxkbcommon);
  fonts Inter and JetBrains Mono are used if installed. Unit: `contrib/systemd/benchit-panel.service`.

## Crates

* `benchit-telemetry-core`: library: `Collector`, `Snapshot` model, `Store`, panel renderers.
* `benchit-telemetry`: binary: daemon, API (`benchit_telemetry::api::router`), CLI (Linux and Windows).
* `benchit-telemetry-panel`: binary `benchit-panel`: native desktop panel.

## Development

```sh
cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace
```

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT) at your option.
Contributions are accepted under the same terms.
