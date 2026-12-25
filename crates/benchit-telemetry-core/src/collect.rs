//! Hardware collection from `/proc`, `/sys` and `nvidia-smi`.
use crate::cpupower::{self, Energy, PkgSource};
use crate::gpu::{GpuConfig, GpuPoller};
use crate::model::*;
use crate::npu;
use crate::nvme::{self, NvmeSource};
use crate::parse::{self, DiskCounters};
use crate::timefmt::now_f64;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Collector settings.
#[derive(Debug, Clone)]
pub struct CollectorConfig {
    /// Filesystem root used to find `proc/` and `sys/` (tests point this at fixtures). On Windows
    /// the default `/` means "this machine" and is read through Win32 calls; any other root is
    /// read as a fixture tree.
    pub root: PathBuf,
    /// Second filesystem to report as `home` when it is a different device from `/`.
    pub home: Option<PathBuf>,
    /// Query NVIDIA GPUs (NVML, falling back to `nvidia-smi`; skipped automatically if neither exists).
    pub nvidia: bool,
    /// Read AMD GPUs from the `amdgpu` driver's sysfs/hwmon files (skipped when none exist).
    pub amd: bool,
    /// How often NVMe temperatures are re-read (each read is a device query).
    pub nvme_period: Duration,
    /// GPU backend settings (timeout, poll period). `gpu.root` is overridden by `root`.
    pub gpu: GpuConfig,
    /// Scan `/proc/<pid>` for the largest resident process.
    pub top_process: bool,
    /// How often the (relatively expensive) top-process scan runs.
    pub top_process_period: Duration,
    /// CPU temperature that raises `WARN_CPU_TEMP`.
    pub cpu_temp_warn_c: f64,
    /// GPU temperature that raises `WARN_GPU_TEMP`.
    pub gpu_temp_warn_c: f64,
}

impl Default for CollectorConfig {
    fn default() -> Self {
        Self {
            root: PathBuf::from("/"),
            home: std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from),
            nvidia: true,
            amd: true,
            nvme_period: Duration::from_secs(10),
            gpu: GpuConfig::default(),
            top_process: true,
            top_process_period: Duration::from_secs(10),
            cpu_temp_warn_c: 95.0,
            gpu_temp_warn_c: 88.0,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct TempSources {
    t1: Option<PathBuf>,
    t2: Option<PathBuf>,
    t3: Option<PathBuf>,
    /// Directory whose `temp*_input` maximum is used as `temp2` (Intel coretemp).
    hottest_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Default)]
struct Prev {
    t: f64,
    cpu: Option<(u64, u64)>,
    disk: HashMap<String, DiskCounters>,
    net: HashMap<String, (u64, u64)>,
    vm: HashMap<String, u64>,
    pkg_uj: Option<u64>,
    psys_uj: Option<u64>,
    /// Cumulative NPU busy time (µs) per NPU index.
    npu_busy_us: HashMap<u32, u64>,
}

/// Stateful collector; call [`Collector::sample`] periodically. Rates are computed from the
/// previous call, so the first sample has no rate values.
pub struct Collector {
    cfg: CollectorConfig,
    host: String,
    cpu_model: Option<String>,
    threads: usize,
    temps: TempSources,
    pkg: Option<PkgSource>,
    psys: Option<Energy>,
    gpu: Option<GpuPoller>,
    nvme: NvmeSource,
    nvme_cache: Option<(Instant, Vec<Nvme>)>,
    /// Number of NVIDIA PCI GPUs; AMD GPU indices start after them so the two never collide.
    nvidia_slots: u32,
    gpu_first: bool,
    prev: Option<Prev>,
    /// Counters at the last storage-interval boundary (see [`Collector::interval_snapshot`]).
    interval_base: Option<Prev>,
    top_proc: Option<(Instant, Option<String>)>,
    discovered: Instant,
}

/// Short host name (`/proc/sys/kernel/hostname` up to the first dot) without building a full [`Collector`].
pub fn hostname(root: &Path) -> String {
    let h = read_trim(root.join("proc/sys/kernel/hostname"));
    #[cfg(windows)]
    let h = h.or_else(|| native_root(root).then(crate::winsys::hostname).flatten());
    h.map(|h| h.split('.').next().unwrap_or("").to_string())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "localhost".into())
}

/// True when `root` means the running machine on Windows (the default `/`), as opposed to a
/// fixture tree.
#[cfg(windows)]
fn native_root(root: &Path) -> bool {
    root == Path::new("/")
}

fn read(p: impl AsRef<Path>) -> Option<String> {
    fs::read_to_string(p).ok()
}

fn read_trim(p: impl AsRef<Path>) -> Option<String> {
    read(p).map(|s| s.trim().to_string())
}

fn read_u64(p: impl AsRef<Path>) -> Option<u64> {
    read_trim(p)?.parse().ok()
}

fn round(v: f64, nd: i32) -> f64 {
    let m = 10f64.powi(nd);
    (v * m).round() / m
}

impl Collector {
    pub fn new(cfg: CollectorConfig) -> Self {
        let host = hostname(&cfg.root);
        let cpuinfo = read(cfg.root.join("proc/cpuinfo")).unwrap_or_default();
        let cpu_model = cpuinfo
            .lines()
            .find(|l| l.starts_with("model name"))
            .and_then(|l| l.split_once(':'))
            .map(|(_, v)| v.trim().to_string());
        let threads = cpuinfo.lines().filter(|l| l.starts_with("processor")).count();
        #[cfg(windows)]
        let (cpu_model, threads) = if native_root(&cfg.root) {
            (cpu_model.or_else(crate::winsys::cpu_model), crate::winsys::cpu_threads().max(threads))
        } else {
            (cpu_model, threads)
        };
        let temps = discover_temps(&cfg.root.join("sys/class/hwmon"));
        let (pkg, psys) = cpupower::discover(&cfg.root);
        let nvidia_slots = crate::gpu::nvidia_pci(&cfg.root).len() as u32;
        let nvme = NvmeSource::new(cfg.root.clone());
        let gpu = cfg.nvidia.then(|| {
            let mut g = cfg.gpu.clone();
            g.root = cfg.root.clone();
            GpuPoller::spawn(g)
        });
        Self {
            cfg,
            host,
            cpu_model,
            threads,
            temps,
            pkg,
            psys,
            gpu,
            nvme,
            nvme_cache: None,
            nvidia_slots,
            gpu_first: true,
            prev: None,
            interval_base: None,
            top_proc: None,
            discovered: Instant::now(),
        }
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    /// Whether a readable package-power source was found (so `pkg_w` can be reported).
    pub fn has_pkg_power(&self) -> bool {
        self.pkg.is_some()
    }

    /// Name of the package-power source in use (`powercap-rapl`, `amd_energy`, `zenpower`,
    /// `amdgpu-socket`), if any.
    pub fn pkg_source(&self) -> Option<&'static str> {
        self.pkg.as_ref().map(PkgSource::src)
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.cfg.root.join(rel)
    }

    /// Take one snapshot.
    pub fn sample(&mut self) -> Snapshot {
        let t = now_f64();
        let mut s = Snapshot { ts: t as i64, host: self.host.clone(), ..Default::default() };
        let prev = self.prev.take();
        let mut cur = Prev { t, ..Default::default() };
        if self.discovered.elapsed() > Duration::from_secs(600) {
            // sensor drivers (k10temp, nvidia, ...) can appear after boot
            self.temps = discover_temps(&self.cfg.root.join("sys/class/hwmon"));
            let (pkg, psys) = cpupower::discover(&self.cfg.root);
            (self.pkg, self.psys) = (pkg, psys);
            self.discovered = Instant::now();
        }

        // CPU
        s.cpu.model = self.cpu_model.clone();
        s.cpu.threads = self.threads;
        cur.cpu = self.cpu_counters();
        s.cpu.mhz = self.cpu_mhz();
        if let Some((a, b, c)) = read(self.p("proc/loadavg")).as_deref().and_then(parse::loadavg) {
            (s.cpu.load1, s.cpu.load5, s.cpu.load15) = (Some(a), Some(b), Some(c));
        }
        let temp = |p: &Option<PathBuf>| p.as_ref().and_then(read_u64).map(|v| round(v as f64 / 1000.0, 1));
        s.cpu.temp_c = temp(&self.temps.t1);
        s.cpu.temp2_c = temp(&self.temps.t2);
        s.cpu.temp3_c = temp(&self.temps.t3);
        if s.cpu.temp2_c.is_none() {
            if let Some(dir) = &self.temps.hottest_dir {
                s.cpu.temp2_c = hottest(dir);
            }
        }
        s.cpu.pkg_src = self.pkg.as_ref().map(|p| p.src().to_string());
        cur.pkg_uj = match &self.pkg {
            Some(PkgSource::Counter { energy, .. }) => read_u64(&energy.path),
            Some(p @ PkgSource::Instant { .. }) => {
                s.cpu.pkg_w = p.instant_watts();
                None
            }
            None => None,
        };
        cur.psys_uj = self.psys.as_ref().and_then(|e| read_u64(&e.path));

        // Memory
        let mi = parse::meminfo(&read(self.p("proc/meminfo")).unwrap_or_default());
        let mb = |k: &str| mi.get(k).map(|v| round(*v as f64 / 1024.0, 0));
        s.mem.total_mb = mb("MemTotal");
        s.mem.avail_mb = mb("MemAvailable");
        if let (Some(t), Some(a)) = (s.mem.total_mb, s.mem.avail_mb) {
            if t > 0.0 {
                s.mem.used_pct = Some(round(100.0 - 100.0 * a / t, 1));
            }
        }
        s.mem.swap_total_mb = mb("SwapTotal");
        if let (Some(t), Some(f)) = (s.mem.swap_total_mb, mb("SwapFree")) {
            s.mem.swap_used_mb = Some((t - f).max(0.0));
        }
        cur.vm = parse::vmstat(&read(self.p("proc/vmstat")).unwrap_or_default());
        #[cfg(windows)]
        if native_root(&self.cfg.root) {
            self.native_memory(&mut s);
        }

        // Disk + filesystems
        let block = self.p("sys/block");
        cur.disk = parse::diskstats(&read(self.p("proc/diskstats")).unwrap_or_default(), |n| {
            block.join(n).join("device").exists()
        });
        #[cfg(windows)]
        if native_root(&self.cfg.root) {
            cur.disk = crate::winsys::disks();
        }
        s.disk.filesystems = self.filesystems();

        // Network
        let netdir = self.p("sys/class/net");
        cur.net = parse::net_dev(&read(self.p("proc/net/dev")).unwrap_or_default(), |n| {
            netdir.join(n).join("device").exists()
        });
        #[cfg(windows)]
        if native_root(&self.cfg.root) {
            cur.net = crate::winsys::net();
        }
        // NPUs first: their busy % is derived from counters in `fill_rates`
        for r in npu::read_all(&self.cfg.root) {
            if let Some(us) = r.busy_us {
                cur.npu_busy_us.insert(r.npu.idx, us);
            }
            s.npus.push(r.npu);
        }
        if let Some(p) = prev.as_ref() {
            self.fill_rates(&mut s, p, &cur);
        }

        // GPUs, fans, battery, processes
        if let Some(g) = &self.gpu {
            // the first call waits for the poller's first result; later calls never block
            let wait = if self.gpu_first { self.cfg.gpu.timeout + Duration::from_secs(1) } else { Duration::ZERO };
            self.gpu_first = false;
            s.gpus = g.latest(wait);
        }
        if self.cfg.amd {
            s.gpus.extend(crate::amdgpu::read_all(&self.cfg.root, self.nvidia_slots));
        }
        // NVMe temperatures (cached between polls), NPUs
        if self.nvme_cache.as_ref().is_none_or(|(t, _)| t.elapsed() >= self.cfg.nvme_period) {
            self.nvme_cache = Some((Instant::now(), self.nvme.poll()));
        }
        s.nvme = self.nvme_cache.as_ref().map(|(_, v)| v.clone()).unwrap_or_default();
        s.nvme_temp_c = nvme::hottest(&s.nvme);
        recompute_totals(&mut s);
        s.fans = fans(&self.p("sys/class/hwmon"));
        s.battery = battery(&self.p("sys/class/power_supply"));
        #[cfg(windows)]
        if native_root(&self.cfg.root) {
            s.battery = crate::winsys::battery();
        }
        if self.cfg.top_process {
            let stale = self.top_proc.as_ref().is_none_or(|(t, _)| t.elapsed() >= self.cfg.top_process_period);
            if stale {
                #[cfg(windows)]
                let top = if native_root(&self.cfg.root) {
                    crate::winsys::top_process()
                } else {
                    top_process(&self.p("proc"))
                };
                #[cfg(not(windows))]
                let top = top_process(&self.p("proc"));
                self.top_proc = Some((Instant::now(), top));
            }
            s.top_proc = self.top_proc.as_ref().and_then(|(_, v)| v.clone());
        }
        s.uptime_s = read(self.p("proc/uptime")).and_then(|u| u.split_whitespace().next().and_then(|x| x.parse().ok()));
        #[cfg(windows)]
        if native_root(&self.cfg.root) {
            s.uptime_s = Some(crate::winsys::uptime_s());
        }
        s.flags = self.flags(&s);
        self.prev = Some(cur);
        s
    }

    /// Fill every counter-derived field of `s` from two counter sets.
    fn fill_rates(&self, s: &mut Snapshot, p: &Prev, cur: &Prev) {
        let dt = (cur.t - p.t).max(1e-3);
        if let (Some((b1, t1)), Some((b0, t0))) = (cur.cpu, p.cpu) {
            if t1 > t0 {
                s.cpu.util_pct = Some(round(100.0 * (b1.saturating_sub(b0)) as f64 / (t1 - t0) as f64, 1));
            }
        }
        let watts = |e: Option<&Energy>, c: Option<u64>, o: Option<u64>| match (e, c, o) {
            (Some(e), Some(c), Some(o)) => {
                parse::wrapping_delta_checked(o, c, e.range).map(|d| round(d as f64 / 1e6 / dt, 1))
            }
            _ => None,
        };
        if let Some(PkgSource::Counter { energy, .. }) = &self.pkg {
            s.cpu.pkg_w = watts(Some(energy), cur.pkg_uj, p.pkg_uj);
        }
        s.cpu.platform_w = watts(self.psys.as_ref(), cur.psys_uj, p.psys_uj);
        for n in &mut s.npus {
            if let (Some(c), Some(o)) = (cur.npu_busy_us.get(&n.idx), p.npu_busy_us.get(&n.idx)) {
                if c >= o {
                    n.busy_pct = Some(round((100.0 * (c - o) as f64 / (dt * 1e6)).min(100.0), 1));
                }
            }
        }
        let rate = |k: &str| match (cur.vm.get(k), p.vm.get(k)) {
            (Some(c), Some(o)) => Some(round(c.saturating_sub(*o) as f64 / dt, 0)),
            _ => None,
        };
        s.mem.majflt_s = rate("pgmajfault");
        s.mem.swpin_s = rate("pswpin");
        s.mem.swpout_s = rate("pswpout");
        let (mut r, mut w, mut busy) = (0u64, 0u64, 0u64);
        for (n, c) in &cur.disk {
            if let Some(o) = p.disk.get(n) {
                r += c.read_bytes.saturating_sub(o.read_bytes);
                w += c.write_bytes.saturating_sub(o.write_bytes);
                // io_ticks is a 32-bit kernel counter: it wraps after ~49.7 days
                busy = busy.max(parse::wrapping_delta(o.io_ticks_ms, c.io_ticks_ms, 1 << 32));
            }
        }
        s.disk.read_mbs = Some(round(r as f64 / dt / 1e6, 2));
        s.disk.write_mbs = Some(round(w as f64 / dt / 1e6, 2));
        s.disk.busy_pct = Some(round((busy as f64 / (dt * 10.0)).min(100.0), 1));
        let (mut rx, mut tx) = (0u64, 0u64);
        for (n, (r, t)) in &cur.net {
            if let Some((or, ot)) = p.net.get(n) {
                rx += r.saturating_sub(*or);
                tx += t.saturating_sub(*ot);
            }
        }
        s.net.rx_mbs = Some(round(rx as f64 / dt / 1e6, 3));
        s.net.tx_mbs = Some(round(tx as f64 / dt / 1e6, 3));
    }

    /// The snapshot to **store** for a storage interval. Every counter-derived field (CPU %,
    /// package/platform watts, fault rates, disk and network throughput) is re-computed as the
    /// average over the whole span since the previous call, rather than over the last tick only.
    /// Call it right after [`Collector::sample`] each time a row is stored. If the span is
    /// longer than `max_span` seconds (suspend, stalled loop) those fields are left empty
    /// instead of averaging across the gap. The first call has no baseline and returns `snap`.
    pub fn interval_snapshot(&mut self, snap: &Snapshot, max_span: f64) -> Snapshot {
        let out = self.interval_snapshot_pending(snap, max_span);
        self.commit_interval();
        out
    }

    /// Like [`Collector::interval_snapshot`] but without starting a new interval: call
    /// [`Collector::commit_interval`] once the row is safely stored, so a failed write does not
    /// lose the interval's counters.
    pub fn interval_snapshot_pending(&self, snap: &Snapshot, max_span: f64) -> Snapshot {
        let mut out = snap.clone();
        if let (Some(base), Some(c)) = (self.interval_base.as_ref(), self.prev.as_ref()) {
            out.cpu.util_pct = None;
            // a point-in-time power reading cannot be recomputed from counters; keep the snapshot's
            if !self.pkg.as_ref().is_some_and(PkgSource::is_instant) {
                out.cpu.pkg_w = None;
            }
            for n in &mut out.npus {
                n.busy_pct = None;
            }
            out.cpu.platform_w = None;
            out.mem.majflt_s = None;
            out.mem.swpin_s = None;
            out.mem.swpout_s = None;
            (out.disk.read_mbs, out.disk.write_mbs, out.disk.busy_pct) = (None, None, None);
            (out.net.rx_mbs, out.net.tx_mbs) = (None, None);
            if c.t > base.t && c.t - base.t <= max_span {
                self.fill_rates(&mut out, base, c);
            }
            recompute_totals(&mut out);
        }
        out
    }

    /// Start a new storage interval at the latest sample's counters.
    pub fn commit_interval(&mut self) {
        self.interval_base = self.prev.clone();
    }

    /// Take two samples `gap` apart and return the second (so rates are populated).
    pub fn sample_with_rates(&mut self, gap: Duration) -> Snapshot {
        if self.prev.is_none() {
            let _ = self.sample();
            std::thread::sleep(gap);
        }
        self.sample()
    }

    fn cpu_counters(&self) -> Option<(u64, u64)> {
        #[cfg(windows)]
        if native_root(&self.cfg.root) {
            return crate::winsys::cpu_times();
        }
        read(self.p("proc/stat")).as_deref().and_then(parse::proc_stat_cpu)
    }

    /// Memory and swap from `GlobalMemoryStatusEx` and the page file list (same units and rounding
    /// as the `/proc/meminfo` path).
    #[cfg(windows)]
    fn native_memory(&self, s: &mut Snapshot) {
        let mb = |b: u64| round(b as f64 / (1024.0 * 1024.0), 0);
        if let Some((total, avail)) = crate::winsys::memory() {
            s.mem.total_mb = Some(mb(total));
            s.mem.avail_mb = Some(mb(avail));
            if total > 0 {
                s.mem.used_pct = Some(round(100.0 - 100.0 * avail as f64 / total as f64, 1));
            }
        }
        if let Some((total, used)) = crate::winsys::swap() {
            s.mem.swap_total_mb = Some(mb(total));
            s.mem.swap_used_mb = Some(mb(used.min(total)));
        }
    }

    fn cpu_mhz(&self) -> Option<f64> {
        #[cfg(windows)]
        if native_root(&self.cfg.root) {
            return crate::winsys::cpu_mhz().map(|m| round(m, 0));
        }
        let dir = self.p("sys/devices/system/cpu");
        let mut sum = 0u64;
        let mut n = 0u64;
        if let Ok(rd) = fs::read_dir(&dir) {
            for e in rd.flatten() {
                let name = e.file_name();
                let name = name.to_string_lossy();
                if name.starts_with("cpu") && name[3..].chars().all(|c| c.is_ascii_digit()) && name.len() > 3 {
                    if let Some(v) = read_u64(e.path().join("cpufreq/scaling_cur_freq")) {
                        sum += v;
                        n += 1;
                    }
                }
            }
        }
        if n > 0 {
            return Some(round(sum as f64 / n as f64 / 1000.0, 0));
        }
        let ci = read(self.p("proc/cpuinfo"))?;
        let v: Vec<f64> = ci
            .lines()
            .filter(|l| l.starts_with("cpu MHz"))
            .filter_map(|l| l.split_once(':')?.1.trim().parse().ok())
            .collect();
        (!v.is_empty()).then(|| round(v.iter().sum::<f64>() / v.len() as f64, 0))
    }

    fn filesystems(&self) -> Vec<Filesystem> {
        let mut out = Vec::new();
        // on Windows the "root" filesystem is the system drive
        #[cfg(windows)]
        let (root, root_label) = if native_root(&self.cfg.root) {
            let r = crate::winsys::system_root();
            let label = r.to_string_lossy().into_owned();
            (r, label)
        } else {
            (self.cfg.root.clone(), "/".to_string())
        };
        #[cfg(not(windows))]
        let (root, root_label) = (self.cfg.root.clone(), String::from("/"));
        let root_dev = statfs(&root).map(|(d, ..)| d);
        if let Some((_, used, total, avail)) = statfs(&root) {
            out.push(fs_entry("root", &root_label, used, total, avail));
        }
        if let Some(home) = &self.cfg.home {
            if let Some((dev, used, total, avail)) = statfs(home) {
                if Some(dev) != root_dev {
                    out.push(fs_entry("home", &home.to_string_lossy(), used, total, avail));
                }
            }
        }
        out
    }

    fn flags(&self, s: &Snapshot) -> Vec<String> {
        let mut f = Vec::new();
        if s.cpu.temp_c.is_some_and(|t| t >= self.cfg.cpu_temp_warn_c) {
            f.push("WARN_CPU_TEMP".into());
        }
        if s.gpus.iter().any(|g| g.temp_c.is_some_and(|t| t >= self.cfg.gpu_temp_warn_c)) {
            f.push("WARN_GPU_TEMP".into());
        }
        if s.mem.used_pct.is_some_and(|u| u >= 90.0) {
            f.push("WARN_MEM_LOW".into());
        }
        if let Some(b) = &s.battery {
            if b.ac_online == Some(false) && b.pct.is_some_and(|p| p <= 15.0) {
                f.push("WARN_BATTERY_LOW".into());
            }
        }
        f
    }
}

fn fs_entry(role: &str, path: &str, used: u64, total: u64, avail: u64) -> Filesystem {
    Filesystem {
        role: role.into(),
        path: path.into(),
        used_gb: round(used as f64 / 1e9, 1),
        total_gb: round(total as f64 / 1e9, 1),
        used_pct: if used + avail > 0 { round(100.0 * used as f64 / (used + avail) as f64, 1) } else { 0.0 },
    }
}

/// `(device id, used bytes, total bytes, bytes available to non-root)` for the filesystem holding `path`.
#[cfg(windows)]
fn statfs(path: &Path) -> Option<(u64, u64, u64, u64)> {
    crate::winsys::statfs(path)
}

/// `(device id, used bytes, total bytes, bytes available to non-root)` for the filesystem holding `path`.
#[cfg(unix)]
fn statfs(path: &Path) -> Option<(u64, u64, u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    let dev = fs::metadata(path).ok()?.dev();
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a valid NUL-terminated path and `st` is a valid out-pointer.
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let frsize = st.f_frsize as u64;
    let total = st.f_blocks as u64 * frsize;
    let free = st.f_bfree as u64 * frsize;
    let avail = st.f_bavail as u64 * frsize;
    // like `df`: percentage of what a normal user can use (excludes root-reserved blocks)
    Some((dev, total.saturating_sub(free), total, avail))
}

fn hwmons(dir: &Path) -> Vec<(String, PathBuf)> {
    let mut v: Vec<(String, PathBuf)> = fs::read_dir(dir)
        .map(|rd| rd.flatten().filter_map(|e| Some((read_trim(e.path().join("name"))?, e.path()))).collect())
        .unwrap_or_default();
    v.sort_by(|a, b| a.1.cmp(&b.1));
    v
}

fn labeled(dir: &Path, prefix: &str) -> Vec<(String, PathBuf)> {
    let mut v: Vec<(String, PathBuf)> = fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    let n = e.file_name().to_string_lossy().to_string();
                    if !(n.starts_with(prefix) && n.ends_with("_input")) {
                        return None;
                    }
                    let base = n.trim_end_matches("_input");
                    let label = read_trim(dir.join(format!("{base}_label"))).unwrap_or_else(|| base.to_string());
                    Some((label, e.path()))
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort_by(|a, b| a.1.cmp(&b.1));
    v
}

fn discover_temps(hwmon: &Path) -> TempSources {
    let mons = hwmons(hwmon);
    if let Some((_, d)) = mons.iter().find(|(n, _)| n == "k10temp") {
        let l = labeled(d, "temp");
        let get = |want: &str| l.iter().find(|(lab, _)| lab == want).map(|(_, p)| p.clone());
        return TempSources {
            t1: get("Tctl").or_else(|| l.first().map(|x| x.1.clone())),
            t2: get("Tccd1"),
            t3: get("Tccd2"),
            hottest_dir: None,
        };
    }
    if let Some((_, d)) = mons.iter().find(|(n, _)| n == "coretemp") {
        let l = labeled(d, "temp");
        let pkg = l.iter().find(|(lab, _)| lab.starts_with("Package")).map(|(_, p)| p.clone());
        return TempSources {
            t1: pkg.or_else(|| l.first().map(|x| x.1.clone())),
            t2: None,
            t3: None,
            hottest_dir: Some(d.clone()),
        };
    }
    for vendor in ["alienware_wmi", "zenpower", "cpu_thermal", "thinkpad", "asus", "dell_smm", "acpitz"] {
        if let Some((_, d)) = mons.iter().find(|(n, _)| n == vendor) {
            let l = labeled(d, "temp");
            let cpu = l.iter().find(|(lab, _)| lab.eq_ignore_ascii_case("cpu")).map(|(_, p)| p.clone());
            return TempSources { t1: cpu.or_else(|| l.first().map(|x| x.1.clone())), ..Default::default() };
        }
    }
    TempSources::default()
}

fn hottest(dir: &Path) -> Option<f64> {
    labeled(dir, "temp")
        .iter()
        .filter(|(label, _)| !label.starts_with("Package"))
        .filter_map(|(_, p)| read_u64(p))
        .max()
        .map(|v| round(v as f64 / 1000.0, 1))
}

/// Top-level RAPL powercap zones (`intel-rapl:N`, also used by AMD Zen through `intel_rapl_msr`)
/// whose `energy_uj` exists but cannot be read by this process. Since Linux 5.10 (CVE-2020-8694)
/// the counter is root-only (`0400`) unless an administrator relaxes it, which leaves
/// `pkg_w`/`platform_w` empty. Returns an empty list when RAPL is readable or absent.
pub fn unreadable_rapl_zones(root: &Path) -> Vec<PathBuf> {
    let powercap = root.join("sys/class/powercap");
    let dirs: Vec<PathBuf> =
        fs::read_dir(&powercap).map(|rd| rd.flatten().map(|e| e.path()).collect()).unwrap_or_default();
    let mut out: Vec<PathBuf> = dirs
        .into_iter()
        .filter(|d| d.file_name().is_some_and(|f| f.to_string_lossy().matches(':').count() == 1))
        .map(|d| d.join("energy_uj"))
        .filter(|e| e.exists() && fs::read_to_string(e).is_err())
        .collect();
    out.sort();
    out
}

fn fans(hwmon: &Path) -> Vec<Fan> {
    let mons = hwmons(hwmon);
    let prefer = mons.iter().find(|(n, _)| n == "alienware_wmi").map(|(_, p)| p.clone());
    let mut out = Vec::new();
    for (name, dir) in &mons {
        if matches!(name.as_str(), "dell_smm" | "dell_ddv") {
            continue;
        }
        if prefer.as_ref().is_some_and(|p| p != dir) {
            continue;
        }
        for (label, p) in labeled(dir, "fan") {
            if let Some(rpm) = read_u64(&p) {
                let label =
                    if label.starts_with("fan") && prefer.is_none() { format!("{name}/{label}") } else { label };
                out.push(Fan { name: label, rpm: rpm as u32 });
            }
        }
    }
    out
}

fn battery(ps: &Path) -> Option<Battery> {
    let mut entries: Vec<PathBuf> = fs::read_dir(ps).ok()?.flatten().map(|e| e.path()).collect();
    entries.sort();
    let mut bats = Vec::new();
    let mut ac_seen = false;
    let mut ac_online = false;
    for p in entries {
        match read_trim(p.join("type")).as_deref() {
            Some("Battery") if read_trim(p.join("scope")).as_deref() != Some("Device") => {
                let pct = read_u64(p.join("capacity")).map(|v| v as f64);
                let status = read_trim(p.join("status"));
                let mut w = read_u64(p.join("power_now")).map(|v| v as f64 / 1e6).or_else(|| {
                    let c = read_u64(p.join("current_now"))? as f64;
                    let v = read_u64(p.join("voltage_now"))? as f64;
                    Some(c * v / 1e12)
                });
                if status.as_deref() == Some("Discharging") {
                    w = w.map(|x| -x.abs());
                }
                // energy_full/energy_now (µWh) weight the percentage when there are several packs
                let full =
                    read_u64(p.join("energy_full")).or_else(|| read_u64(p.join("charge_full"))).map(|v| v as f64);
                bats.push((pct, w, status, full));
            }
            // USB-C power delivery supplies count as external power too
            Some("Mains") | Some("USB") => {
                if let Some(v) = read_u64(p.join("online")) {
                    ac_seen = true;
                    ac_online |= v == 1;
                }
            }
            _ => {}
        }
    }
    if bats.is_empty() {
        return None;
    }
    let weight_total: f64 = bats.iter().filter_map(|b| b.3).sum();
    let pct = if bats.len() == 1 || weight_total <= 0.0 {
        bats[0].0
    } else {
        let sum: f64 = bats.iter().filter_map(|b| Some(b.0? * b.3?)).sum();
        Some(round(sum / weight_total, 0))
    };
    let watts = bats.iter().filter_map(|b| b.1).fold(None, |a: Option<f64>, x| Some(a.unwrap_or(0.0) + x));
    let status = bats.iter().find(|b| b.2.as_deref() == Some("Discharging")).or(bats.first()).and_then(|b| b.2.clone());
    Some(Battery { pct, watts: watts.map(|x| round(x, 2)), status, ac_online: ac_seen.then_some(ac_online) })
}

/// GPU board power + CPU package power (both estimates; see `energy_sources` in summaries).
/// Computed from whatever is available; `None` only when there is neither a GPU power reading
/// nor a CPU package reading. An integrated GPU's hwmon power is the whole APU socket (CPU, iGPU
/// and SoC), not board power, so integrated GPUs never count toward `gpu_total_w` or the
/// estimated total. The CPU package power covers them: it is the socket reading itself
/// (`amdgpu-socket`) or RAPL, which includes the iGPU too.
pub fn recompute_totals(s: &mut Snapshot) {
    let boards: Vec<&Gpu> = s.gpus.iter().filter(|g| g.integrated != Some(true)).collect();
    s.gpu_total_w = (!boards.is_empty()).then(|| round(boards.iter().filter_map(|g| g.power_w).sum::<f64>(), 1));
    s.est_total_w = match (s.gpu_total_w, s.cpu.pkg_w) {
        (None, None) => None,
        (g, c) => Some(round(g.unwrap_or(0.0) + c.unwrap_or(0.0), 1)),
    };
}

fn top_process(proc_dir: &Path) -> Option<String> {
    #[cfg(unix)]
    // SAFETY: sysconf has no preconditions; it only reads a system constant.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
    #[cfg(not(unix))]
    let page = 4096u64;
    let mut best: Option<(u64, String)> = None;
    for e in fs::read_dir(proc_dir).ok()?.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if !name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Some(statm) = read(e.path().join("statm")) else { continue };
        let rss = statm.split_whitespace().nth(1).and_then(|x| x.parse::<u64>().ok()).unwrap_or(0) * page;
        if best.as_ref().is_none_or(|(b, _)| rss > *b) {
            if let Some(comm) = read_trim(e.path().join("comm")) {
                best = Some((rss, comm));
            }
        }
    }
    best.map(|(rss, comm)| format!("{}:{}", rss / (1024 * 1024), comm))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(root: &Path, rel: &str, content: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, content).unwrap();
    }

    /// The default root on Windows means "this machine": every reading comes from Win32.
    #[cfg(windows)]
    #[test]
    fn native_windows_sample_reports_this_machine() {
        let mut c = Collector::new(CollectorConfig { nvidia: false, amd: false, ..Default::default() });
        let s = c.sample_with_rates(Duration::from_millis(600));
        assert!(!s.host.is_empty() && s.host != "localhost", "{}", s.host);
        assert!(s.cpu.threads >= 1);
        assert!(s.cpu.model.as_deref().is_some_and(|m| !m.is_empty()));
        assert!(s.cpu.util_pct.is_some_and(|u| (0.0..=100.0).contains(&u)), "{:?}", s.cpu.util_pct);
        assert!(s.mem.total_mb.is_some_and(|t| t > 256.0));
        assert!(s.mem.used_pct.is_some_and(|u| (0.0..=100.0).contains(&u)));
        assert!(s.mem.swap_total_mb.is_some());
        let root = s.fs("root").expect("system drive");
        assert!(root.path.ends_with(":\\") && root.total_gb > 1.0, "{root:?}");
        assert!(s.disk.read_mbs.is_some() && s.disk.write_mbs.is_some() && s.disk.busy_pct.is_some());
        assert!(s.net.rx_mbs.is_some() && s.net.tx_mbs.is_some());
        assert!(s.uptime_s.is_some_and(|u| u > 0.0));
        assert!(s.top_proc.as_deref().is_some_and(|p| p.contains(':')));
        // and the panel text built from it names the drive instead of "/"
        let text = crate::panel::text(&s, 200);
        assert!(text.contains("DISK C:") || text.contains("DISK D:"), "{text}");
    }

    #[test]
    fn fixture_tree() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        w(r, "proc/sys/kernel/hostname", "testbox.example\n");
        w(r, "proc/cpuinfo", "processor\t: 0\nmodel name\t: Test CPU 8-Core\ncpu MHz\t\t: 3000.0\nprocessor\t: 1\n");
        w(r, "proc/stat", "cpu  100 0 100 800 0 0 0 0 0 0\n");
        w(r, "proc/loadavg", "1.00 0.50 0.25 1/100 1\n");
        w(r, "proc/meminfo", "MemTotal: 8192000 kB\nMemAvailable: 4096000 kB\nSwapTotal: 1024 kB\nSwapFree: 1024 kB\n");
        w(r, "proc/vmstat", "pgmajfault 10\npswpin 0\npswpout 0\n");
        w(r, "proc/diskstats", " 8 0 sda 1 0 100 0 1 0 100 0 0 10 0\n");
        w(r, "sys/block/sda/device/x", "");
        w(r, "proc/net/dev", "h\nh\n eth0: 1000 0 0 0 0 0 0 0 2000 0 0 0 0 0 0 0\n");
        w(r, "sys/class/net/eth0/device/x", "");
        w(r, "sys/class/hwmon/hwmon0/name", "k10temp\n");
        w(r, "sys/class/hwmon/hwmon0/temp1_input", "55250\n");
        w(r, "sys/class/hwmon/hwmon0/temp1_label", "Tctl\n");
        w(r, "sys/class/hwmon/hwmon0/temp3_input", "48000\n");
        w(r, "sys/class/hwmon/hwmon0/temp3_label", "Tccd1\n");
        w(r, "sys/class/hwmon/hwmon1/name", "nct6798\n");
        w(r, "sys/class/hwmon/hwmon1/fan1_input", "1200\n");
        w(r, "sys/class/power_supply/BAT0/type", "Battery\n");
        w(r, "sys/class/power_supply/BAT0/capacity", "80\n");
        w(r, "sys/class/power_supply/BAT0/status", "Discharging\n");
        w(r, "sys/class/power_supply/BAT0/power_now", "15000000\n");
        w(r, "sys/class/power_supply/AC/type", "Mains\n");
        w(r, "sys/class/power_supply/AC/online", "0\n");
        let cfg = CollectorConfig {
            root: r.to_path_buf(),
            home: None,
            nvidia: false,
            top_process: false,
            ..Default::default()
        };
        let mut c = Collector::new(cfg);
        assert_eq!(c.host(), "testbox");
        let s1 = c.sample();
        assert_eq!(s1.cpu.util_pct, None);
        w(r, "proc/stat", "cpu  200 0 200 1400 0 0 0 0 0 0\n");
        w(r, "proc/net/dev", "h\nh\n eth0: 1001000 0 0 0 0 0 0 0 2000 0 0 0 0 0 0 0\n");
        std::thread::sleep(Duration::from_millis(50));
        let s = c.sample();
        assert_eq!(s.cpu.model.as_deref(), Some("Test CPU 8-Core"));
        assert_eq!(s.cpu.threads, 2);
        assert_eq!(s.cpu.util_pct, Some(25.0));
        assert_eq!(s.cpu.temp_c, Some(55.3));
        assert_eq!(s.cpu.temp2_c, Some(48.0));
        assert_eq!(s.cpu.mhz, Some(3000.0));
        assert_eq!(s.mem.used_pct, Some(50.0));
        assert!(s.net.rx_mbs.unwrap() > 0.0);
        assert_eq!(s.fans, vec![Fan { name: "nct6798/fan1".into(), rpm: 1200 }]);
        let b = s.battery.unwrap();
        assert_eq!(b.watts, Some(-15.0));
        assert_eq!(b.ac_online, Some(false));
        assert!(s.gpus.is_empty());
        assert_eq!(s.est_total_w, None);
    }

    fn basic(r: &Path) {
        w(r, "proc/sys/kernel/hostname", "box\n");
        w(r, "proc/cpuinfo", "processor\t: 0\nmodel name\t: X\n");
        w(r, "proc/stat", "cpu  100 0 100 800 0 0 0 0 0 0\n");
        w(r, "proc/loadavg", "1 1 1 1/1 1\n");
        w(r, "proc/meminfo", "MemTotal: 1000 kB\nMemAvailable: 500 kB\n");
        w(r, "proc/vmstat", "pgmajfault 0\n");
        w(r, "proc/diskstats", " 8 0 sda 1 0 100 0 1 0 100 0 0 10 0\n");
        w(r, "sys/block/sda/device/x", "");
        w(r, "proc/net/dev", "h\nh\n eth0: 1000 0 0 0 0 0 0 0 2000 0 0 0 0 0 0 0\n");
        w(r, "sys/class/net/eth0/device/x", "");
    }

    fn quiet(r: &Path) -> Collector {
        Collector::new(CollectorConfig {
            root: r.to_path_buf(),
            home: None,
            nvidia: false,
            top_process: false,
            ..Default::default()
        })
    }

    #[test]
    fn stored_values_average_the_whole_interval_not_the_last_tick() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        basic(r);
        let mut c = quiet(r);
        let s0 = c.sample();
        let _ = c.interval_snapshot(&s0, 1e6); // baseline
                                               // tick 1: 1 MB received, CPU busy
        std::thread::sleep(Duration::from_millis(30));
        w(r, "proc/net/dev", "h\nh\n eth0: 1001000 0 0 0 0 0 0 0 2000 0 0 0 0 0 0 0\n");
        w(r, "proc/stat", "cpu  200 0 100 900 0 0 0 0 0 0\n");
        let t1 = c.sample();
        assert!(t1.net.rx_mbs.unwrap() > 0.0);
        // tick 2: idle again. The tick values say "nothing happened", the interval value must not.
        std::thread::sleep(Duration::from_millis(30));
        w(r, "proc/stat", "cpu  200 0 100 1000 0 0 0 0 0 0\n");
        let t2 = c.sample();
        assert_eq!(t2.net.rx_mbs, Some(0.0));
        assert_eq!(t2.cpu.util_pct, Some(0.0));
        let stored = c.interval_snapshot(&t2, 1e6);
        assert!(stored.net.rx_mbs.unwrap() > 0.0, "traffic from the first tick is part of the interval");
        let util = stored.cpu.util_pct.unwrap();
        assert!((util - 100.0 / 3.0).abs() < 0.1, "100 busy of 300 total jiffies = 33.3 %, got {util}");
        // the next interval starts fresh
        std::thread::sleep(Duration::from_millis(10));
        let t3 = c.sample();
        let stored3 = c.interval_snapshot(&t3, 1e6);
        assert_eq!(stored3.net.rx_mbs, Some(0.0));
    }

    #[test]
    fn interval_snapshot_does_not_average_across_a_gap() {
        let d = tempfile::tempdir().unwrap();
        basic(d.path());
        let mut c = quiet(d.path());
        let s0 = c.sample();
        let _ = c.interval_snapshot(&s0, 0.01);
        std::thread::sleep(Duration::from_millis(60));
        let s1 = c.sample();
        let stored = c.interval_snapshot(&s1, 0.01); // span 60 ms > max_span 10 ms
        assert_eq!((stored.cpu.util_pct, stored.net.rx_mbs, stored.disk.read_mbs), (None, None, None));
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_rapl_zones_lists_root_only_counters() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        assert!(unreadable_rapl_zones(r).is_empty(), "no powercap at all");
        w(r, "sys/class/powercap/intel-rapl:0/name", "package-0\n");
        w(r, "sys/class/powercap/intel-rapl:0/energy_uj", "5000000\n");
        w(r, "sys/class/powercap/intel-rapl:0:0/energy_uj", "1\n");
        assert!(unreadable_rapl_zones(r).is_empty(), "readable counter");
        assert!(quiet(r).has_pkg_power());
        let e = r.join("sys/class/powercap/intel-rapl:0/energy_uj");
        fs::set_permissions(&e, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read_to_string(&e).is_ok() {
            return; // running as root: permissions are not enforced
        }
        assert_eq!(unreadable_rapl_zones(r), vec![e.clone()]);
        assert!(!quiet(r).has_pkg_power());
        assert_eq!(quiet(r).sample().cpu.pkg_w, None);
        fs::set_permissions(&e, fs::Permissions::from_mode(0o644)).unwrap();
    }

    // the fixture directories have colons in their names, which Windows file names cannot
    #[cfg(unix)]
    #[test]
    fn rapl_wrap_without_range_skips_the_sample() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        basic(r);
        w(r, "sys/class/powercap/intel-rapl:0/name", "package-0\n");
        w(r, "sys/class/powercap/intel-rapl:0/energy_uj", "5000000\n");
        let mut c = quiet(r);
        let _ = c.sample();
        std::thread::sleep(Duration::from_millis(20));
        w(r, "sys/class/powercap/intel-rapl:0/energy_uj", "100\n"); // went backwards, range unknown
        assert_eq!(c.sample().cpu.pkg_w, None);
        // with a known range the wrap is accounted for
        w(r, "sys/class/powercap/intel-rapl:0/max_energy_range_uj", "10000000\n");
        let mut c = quiet(r);
        w(r, "sys/class/powercap/intel-rapl:0/energy_uj", "9000000\n");
        let _ = c.sample();
        std::thread::sleep(Duration::from_millis(20));
        w(r, "sys/class/powercap/intel-rapl:0/energy_uj", "1000000\n");
        assert!(c.sample().cpu.pkg_w.unwrap() > 0.0);
    }

    #[test]
    fn disk_busy_counter_wraps_at_32_bits() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        basic(r);
        w(r, "proc/diskstats", " 8 0 sda 1 0 100 0 1 0 100 0 0 4294967290 0\n");
        let mut c = quiet(r);
        let _ = c.sample();
        std::thread::sleep(Duration::from_millis(20));
        w(r, "proc/diskstats", " 8 0 sda 1 0 100 0 1 0 100 0 0 10 0\n"); // wrapped: +16 ms busy
        let busy = c.sample().disk.busy_pct.unwrap();
        assert!(busy > 0.0 && busy <= 100.0, "{busy}");
    }

    #[test]
    fn batteries_are_summed_and_ac_includes_usb_c() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        basic(r);
        for (n, cap, full, pw) in [("BAT0", "50", "30000000", "5000000"), ("BAT1", "100", "10000000", "1000000")] {
            w(r, &format!("sys/class/power_supply/{n}/type"), "Battery\n");
            w(r, &format!("sys/class/power_supply/{n}/capacity"), &format!("{cap}\n"));
            w(r, &format!("sys/class/power_supply/{n}/energy_full"), &format!("{full}\n"));
            w(r, &format!("sys/class/power_supply/{n}/status"), "Discharging\n");
            w(r, &format!("sys/class/power_supply/{n}/power_now"), &format!("{pw}\n"));
        }
        w(r, "sys/class/power_supply/AC/type", "Mains\n");
        w(r, "sys/class/power_supply/AC/online", "0\n");
        w(r, "sys/class/power_supply/ucsi-source-psy-1/type", "USB\n");
        w(r, "sys/class/power_supply/ucsi-source-psy-1/online", "1\n");
        let b = quiet(r).sample().battery.unwrap();
        assert_eq!(b.pct, Some(63.0), "(50*30 + 100*10) / 40 = 62.5 weighted by capacity");
        assert_eq!(b.watts, Some(-6.0));
        assert_eq!(b.ac_online, Some(true));
    }

    #[test]
    fn intel_temp2_is_not_suppressed_when_equal_to_package() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        basic(r);
        w(r, "sys/class/hwmon/hwmon0/name", "coretemp\n");
        w(r, "sys/class/hwmon/hwmon0/temp1_label", "Package id 0\n");
        w(r, "sys/class/hwmon/hwmon0/temp1_input", "60000\n");
        w(r, "sys/class/hwmon/hwmon0/temp2_label", "Core 0\n");
        w(r, "sys/class/hwmon/hwmon0/temp2_input", "60000\n");
        let s = quiet(r).sample();
        assert_eq!((s.cpu.temp_c, s.cpu.temp2_c), (Some(60.0), Some(60.0)));
    }

    // ---- AMD APU without readable powercap, NVMe, NPU ----------------------------------

    fn amd_basic(r: &Path) {
        basic(r);
        w(
            r,
            "proc/cpuinfo",
            "processor\t: 0\nvendor_id\t: AuthenticAMD\nmodel name\t: AMD Ryzen AI 9 HX 470 w/ Radeon 890M\n",
        );
    }

    #[cfg(unix)]
    #[test]
    fn amd_apu_package_power_comes_from_the_igpu_socket_sensor() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        amd_basic(r);
        crate::amdgpu::fixtures::amd_card(r, false, "power1_average", "30500000\n");
        let mut c = quiet(r);
        assert_eq!(c.pkg_source(), Some("amdgpu-socket"));
        let s = c.sample();
        assert_eq!(s.cpu.pkg_w, Some(30.5), "available on the very first sample, no counters needed");
        assert_eq!(s.cpu.pkg_src.as_deref(), Some("amdgpu-socket"));
        assert_eq!(s.gpus.len(), 1);
        assert_eq!((s.gpus[0].vendor.as_deref(), s.gpus[0].integrated), (Some("amd"), Some(true)));
        assert_eq!(s.gpu_total_w, None, "an iGPU's power is socket power, not board power");
        assert_eq!(s.gpus[0].power_w, Some(30.5), "the iGPU row keeps the reading (shown as socket power)");
        assert_eq!(s.est_total_w, Some(30.5), "socket power already includes the iGPU: not counted twice");
        assert!(s.nvme.is_empty() && s.nvme_temp_c.is_none() && s.npus.is_empty());
        // the stored interval snapshot keeps the point reading
        let st = c.interval_snapshot(&s, 1e6);
        let s2 = c.sample();
        let st2 = c.interval_snapshot(&s2, 1e6);
        assert_eq!(st.cpu.pkg_w, Some(30.5));
        assert_eq!(st2.cpu.pkg_w, Some(30.5));
    }

    #[cfg(unix)]
    #[test]
    fn strix_point_layout_is_an_apu_and_the_igpu_is_not_summed() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        amd_basic(r);
        // no mem_info_vram_vendor, 2 GiB carve-out, 53 W reported by amdgpu
        crate::amdgpu::fixtures::amd_card_with(r, None, "0x150e", 2147483648, "power1_input", "53000000\n");
        let s = quiet(r).sample();
        assert_eq!(s.gpus[0].integrated, Some(true));
        assert_eq!((s.cpu.pkg_w, s.cpu.pkg_src.as_deref()), (Some(53.0), Some("amdgpu-socket")));
        assert_eq!((s.gpu_total_w, s.est_total_w), (None, Some(53.0)));
    }

    #[test]
    fn rapl_package_power_plus_an_igpu_does_not_double_count() {
        let mut s = Snapshot {
            gpus: vec![
                Gpu { idx: 0, power_w: Some(40.0), integrated: None, ..Default::default() },
                Gpu { idx: 1, power_w: Some(25.0), integrated: Some(true), ..Default::default() },
            ],
            ..Default::default()
        };
        s.cpu.pkg_w = Some(30.0);
        s.cpu.pkg_src = Some("powercap-rapl".into());
        recompute_totals(&mut s);
        assert_eq!((s.gpu_total_w, s.est_total_w), (Some(40.0), Some(70.0)));
    }

    #[test]
    fn amd_energy_counter_gives_watts_between_samples() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        amd_basic(r);
        w(r, "sys/class/hwmon/hwmon1/name", "amd_energy\n");
        w(r, "sys/class/hwmon/hwmon1/energy1_label", "Esocket0\n");
        w(r, "sys/class/hwmon/hwmon1/energy1_input", "1000000\n");
        let mut c = quiet(r);
        assert_eq!(c.pkg_source(), Some("amd_energy"));
        let s0 = c.sample();
        assert_eq!(s0.cpu.pkg_w, None, "a counter needs two samples");
        std::thread::sleep(Duration::from_millis(50));
        w(r, "sys/class/hwmon/hwmon1/energy1_input", "6000000\n");
        let s1 = c.sample();
        let w1 = s1.cpu.pkg_w.unwrap();
        assert!(w1 > 10.0 && w1 < 200.0, "5 J in ~50 ms is about 100 W, got {w1}");
        assert_eq!(s1.est_total_w, Some(w1), "total from the CPU alone when there is no GPU");
    }

    #[test]
    fn total_is_hidden_only_when_nothing_is_available() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        amd_basic(r);
        let s = quiet(r).sample();
        assert_eq!((s.cpu.pkg_w, s.gpu_total_w, s.est_total_w), (None, None, None));
        // a dGPU with power but no CPU package reading still yields a total (gpus only)
        let mut s2 =
            Snapshot { gpus: vec![Gpu { idx: 0, power_w: Some(50.0), ..Default::default() }], ..Default::default() };
        recompute_totals(&mut s2);
        assert_eq!(s2.est_total_w, Some(50.0));
        // RAPL-style: discrete GPU is added to the package power
        s2.cpu.pkg_w = Some(20.0);
        s2.cpu.pkg_src = Some("powercap-rapl".into());
        recompute_totals(&mut s2);
        assert_eq!(s2.est_total_w, Some(70.0));
        // APU socket power + a discrete GPU: iGPU excluded, dGPU added
        s2.cpu.pkg_src = Some("amdgpu-socket".into());
        s2.gpus.push(Gpu { idx: 1, power_w: Some(30.0), integrated: Some(true), ..Default::default() });
        recompute_totals(&mut s2);
        assert_eq!(s2.est_total_w, Some(70.0));
    }

    #[cfg(unix)]
    #[test]
    fn npu_busy_percent_is_derived_from_the_counter() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        basic(r);
        let dev = r.join("sys/devices/pci0000:00/0000:00:0b.0");
        std::fs::create_dir_all(dev.join("accel/accel0")).unwrap();
        std::fs::create_dir_all(r.join("sys/bus/pci/drivers/intel_vpu")).unwrap();
        std::os::unix::fs::symlink(r.join("sys/bus/pci/drivers/intel_vpu"), dev.join("driver")).unwrap();
        std::fs::create_dir_all(r.join("sys/class/accel")).unwrap();
        std::os::unix::fs::symlink(dev.join("accel/accel0"), r.join("sys/class/accel/accel0")).unwrap();
        std::os::unix::fs::symlink(&dev, dev.join("accel/accel0/device")).unwrap();
        w(&dev, "npu_busy_time_us", "0\n");
        w(&dev, "npu_current_frequency_mhz", "1000\n");
        let mut c = quiet(r);
        let s0 = c.sample();
        assert_eq!(s0.npus.len(), 1);
        assert_eq!(s0.npus[0].busy_pct, None, "no rate on the first sample");
        std::thread::sleep(Duration::from_millis(100));
        w(&dev, "npu_busy_time_us", "50000\n"); // 50 ms busy in ~100 ms
        let s1 = c.sample();
        let b = s1.npus[0].busy_pct.unwrap();
        assert!(b > 10.0 && b <= 100.0, "{b}");
        assert_eq!(s1.npus[0].mhz, Some(1000.0));
    }

    #[test]
    fn nvme_is_read_and_cached_between_polls() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        basic(r);
        w(r, "sys/class/hwmon/hwmon3/name", "nvme\n");
        w(r, "sys/class/hwmon/hwmon3/temp1_label", "Composite\n");
        w(r, "sys/class/hwmon/hwmon3/temp1_input", "40000\n");
        let mut c = quiet(r);
        let s = c.sample();
        assert_eq!(s.nvme_temp_c, Some(40.0));
        w(r, "sys/class/hwmon/hwmon3/temp1_input", "70000\n");
        assert_eq!(c.sample().nvme_temp_c, Some(40.0), "re-read only every nvme_period");
    }
}
