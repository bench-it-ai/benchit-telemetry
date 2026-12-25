//! CPU package power without root.
//!
//! Sources, tried in this order (the first that works wins):
//!
//! 1. `powercap-rapl`: `sys/class/powercap/intel-rapl:N/energy_uj` for the `package` zone
//!    (Intel, and AMD Zen through `intel_rapl_msr`). Since Linux 5.10 the file is `0400 root`
//!    unless an administrator relaxes it (e.g. with a udev rule), so it is often unreadable.
//! 2. `amd_energy` (also `zenergy`): hwmon `energy*_input` labeled `Esocket*`, a cumulative µJ counter.
//! 3. `zenpower`: hwmon `power*_input` (µW), the SVI2 core and SoC rails added together.
//! 4. `amdgpu-socket`: on an AMD **APU** the integrated GPU's hwmon `power1_average` /
//!    `power1_input` is the whole socket's power (CPU cores, iGPU and SoC), the only power
//!    figure an unprivileged user can read there. It is used only when the CPU is AMD and there
//!    is exactly one integrated amdgpu device (see [`amdgpu::is_integrated`]). Discrete AMD cards
//!    are ignored. An NVIDIA dGPU does not matter: the APU's SMU reports its own socket, and the
//!    NVIDIA card sits on a separate power rail. The figure is labeled with its source so nobody
//!    mistakes it for CPU-core-only power.
use crate::amdgpu;
use crate::sysfs::*;
use std::path::{Path, PathBuf};

/// A cumulative energy counter in µJ.
#[derive(Debug, Clone)]
pub struct Energy {
    pub path: PathBuf,
    pub range: u64,
}

/// A readable package-power source.
#[derive(Debug, Clone)]
pub enum PkgSource {
    /// Cumulative counter; watts come from the difference between two reads.
    Counter { energy: Energy, src: &'static str },
    /// Instantaneous power files (µW) that are summed.
    Instant { paths: Vec<PathBuf>, src: &'static str },
}

impl PkgSource {
    pub fn src(&self) -> &'static str {
        match self {
            PkgSource::Counter { src, .. } | PkgSource::Instant { src, .. } => src,
        }
    }

    pub fn is_instant(&self) -> bool {
        matches!(self, PkgSource::Instant { .. })
    }

    /// Instantaneous watts (0.1 W), for `Instant` sources.
    pub fn instant_watts(&self) -> Option<f64> {
        let PkgSource::Instant { paths, .. } = self else { return None };
        let mut sum = 0u64;
        for p in paths {
            sum += read_u64(p)?;
        }
        Some(round(sum as f64 / 1e6, 1))
    }
}

/// Top-level RAPL zones: `(package, psys)`.
pub fn discover_rapl(powercap: &Path) -> (Option<Energy>, Option<Energy>) {
    let (mut pkg, mut psys) = (None, None);
    let mut dirs: Vec<PathBuf> =
        std::fs::read_dir(powercap).map(|rd| rd.flatten().map(|e| e.path()).collect()).unwrap_or_default();
    dirs.sort();
    for d in dirs {
        let fname = d.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default();
        // top-level zones only (intel-rapl:0, not intel-rapl:0:0)
        if fname.matches(':').count() != 1 {
            continue;
        }
        let e = d.join("energy_uj");
        if std::fs::read_to_string(&e).is_err() {
            continue; // usually root-only
        }
        let en = Energy { path: e, range: read_u64(d.join("max_energy_range_uj")).unwrap_or(0) };
        match read_trim(d.join("name")).as_deref() {
            Some("package-0") | Some("package") if pkg.is_none() => pkg = Some(en),
            Some("psys") | Some("platform") if psys.is_none() => psys = Some(en),
            _ => {}
        }
    }
    (pkg, psys)
}

fn is_amd_cpu(root: &Path) -> bool {
    read(root.join("proc/cpuinfo"))
        .is_some_and(|c| c.lines().any(|l| l.starts_with("vendor_id") && l.contains("AuthenticAMD")))
}

/// Non-RAPL package power sources, in order. `None` if nothing readable exists.
pub fn discover_fallback(root: &Path) -> Option<PkgSource> {
    let mons = hwmon_dirs(&root.join("sys/class/hwmon"));
    // amd_energy / zenergy: socket energy counter
    for (name, dir) in &mons {
        if name == "amd_energy" || name == "zenergy" {
            let sock = hwmon_inputs(dir, "energy")
                .into_iter()
                .find(|(l, p)| l.starts_with("Esocket") && read_u64(p).is_some());
            if let Some((_, path)) = sock {
                return Some(PkgSource::Counter { energy: Energy { path, range: 0 }, src: "amd_energy" });
            }
        }
    }
    // zenpower: SVI2 core + SoC rails (µW)
    for (name, dir) in &mons {
        if name == "zenpower" {
            let rails: Vec<PathBuf> = hwmon_inputs(dir, "power")
                .into_iter()
                .filter(|(l, p)| l.starts_with("SVI2_P") && read_u64(p).is_some())
                .map(|(_, p)| p)
                .collect();
            if !rails.is_empty() {
                return Some(PkgSource::Instant { paths: rails, src: "zenpower" });
            }
        }
    }
    // APU socket power through the integrated GPU
    if is_amd_cpu(root) {
        let devs = amdgpu::discover(root);
        let mut igpus = devs.iter().filter(|d| d.integrated);
        if let (Some(d), None) = (igpus.next(), igpus.next()) {
            if let Some(p) = amdgpu::power_path(d) {
                return Some(PkgSource::Instant { paths: vec![p], src: "amdgpu-socket" });
            }
        }
    }
    None
}

/// Package source and platform (psys) counter for `root`: RAPL first, then the fallbacks.
pub fn discover(root: &Path) -> (Option<PkgSource>, Option<Energy>) {
    let (pkg, psys) = discover_rapl(&root.join("sys/class/powercap"));
    let src = match pkg {
        Some(energy) => Some(PkgSource::Counter { energy, src: "powercap-rapl" }),
        None => discover_fallback(root),
    };
    (src, psys)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::amdgpu::fixtures::*;

    fn cpuinfo(r: &Path, vendor: &str) {
        w(r, "proc/cpuinfo", &format!("processor\t: 0\nvendor_id\t: {vendor}\nmodel name\t: X\n"));
    }

    #[test]
    fn rapl_wins_when_readable() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        cpuinfo(r, "AuthenticAMD");
        w(r, "sys/class/powercap/intel-rapl:0/name", "package-0\n");
        w(r, "sys/class/powercap/intel-rapl:0/energy_uj", "5\n");
        w(r, "sys/class/powercap/intel-rapl:0/max_energy_range_uj", "1000\n");
        amd_card(r, false, "power1_average", "30000000\n");
        let (s, _) = discover(r);
        assert_eq!(s.unwrap().src(), "powercap-rapl");
    }

    #[test]
    fn apu_with_unreadable_powercap_uses_amdgpu_socket_power() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        cpuinfo(r, "AuthenticAMD");
        w(r, "sys/class/powercap/intel-rapl:0/name", "package-0\n");
        w(r, "sys/class/powercap/intel-rapl:0/energy_uj", "5\n");
        std::fs::set_permissions(
            r.join("sys/class/powercap/intel-rapl:0/energy_uj"),
            std::fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        amd_card(r, false, "power1_average", "30500000\n");
        let (s, _) = discover(r);
        let s = s.unwrap();
        // root can read mode-000 files, so only assert the fallback when the file is unreadable
        if std::fs::read_to_string(r.join("sys/class/powercap/intel-rapl:0/energy_uj")).is_err() {
            assert_eq!(s.src(), "amdgpu-socket");
            assert_eq!(s.instant_watts(), Some(30.5));
            assert!(s.is_instant());
        }
    }

    #[test]
    fn apu_without_powercap_at_all() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        cpuinfo(r, "AuthenticAMD");
        amd_card(r, false, "power1_input", "12300000\n");
        let (s, psys) = discover(r);
        assert!(psys.is_none());
        let s = s.unwrap();
        assert_eq!((s.src(), s.instant_watts()), ("amdgpu-socket", Some(12.3)));
    }

    #[test]
    fn amdgpu_fallback_is_refused_for_dgpu_or_intel_cpu() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        cpuinfo(r, "AuthenticAMD");
        amd_card(r, true, "power1_average", "100000000\n"); // discrete card
        assert!(discover(r).0.is_none());
        let d2 = tempfile::tempdir().unwrap();
        cpuinfo(d2.path(), "GenuineIntel");
        amd_card(d2.path(), false, "power1_average", "1000000\n");
        assert!(discover(d2.path()).0.is_none(), "Intel CPU + AMD iGPU is not an APU socket");
    }

    #[test]
    fn strix_point_layout_without_vram_vendor_uses_socket_power() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        cpuinfo(r, "AuthenticAMD");
        amd_card_with(r, None, "0x150e", 2147483648, "power1_input", "53000000\n");
        w(r, "sys/devices/pci0000:00/0000:c4:00.0/hwmon/hwmon7/power1_average", "52000000\n");
        for (i, n) in ["acpitz", "r8169", "r8169", "k10temp", "mt7925_phy0"].iter().enumerate() {
            w(r, &format!("sys/class/hwmon/hwmon{}/name", i + 10), &format!("{n}\n"));
        }
        let s = discover(r).0.unwrap();
        assert_eq!((s.src(), s.instant_watts()), ("amdgpu-socket", Some(52.0)), "power1_average comes first");
    }

    #[test]
    fn nvidia_dgpu_next_to_an_apu_does_not_block_socket_power() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        cpuinfo(r, "AuthenticAMD");
        amd_card_with(r, None, "0x1681", 536870912, "power1_average", "18000000\n");
        w(r, "sys/bus/pci/devices/0000:01:00.0/vendor", "0x10de\n");
        w(r, "sys/bus/pci/devices/0000:01:00.0/class", "0x030000\n");
        let s = discover(r).0.unwrap();
        assert_eq!((s.src(), s.instant_watts()), ("amdgpu-socket", Some(18.0)));
    }

    #[test]
    fn dgpu_without_vram_vendor_file_is_not_a_socket() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        cpuinfo(r, "AuthenticAMD");
        amd_card_with(r, None, "0x73ff", 8 << 30, "power1_average", "100000000\n");
        assert!(discover(r).0.is_none());
    }

    #[test]
    fn amd_energy_counter_before_zenpower_before_amdgpu() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        cpuinfo(r, "AuthenticAMD");
        amd_card(r, false, "power1_average", "9000000\n");
        w(r, "sys/class/hwmon/hwmon1/name", "zenpower\n");
        w(r, "sys/class/hwmon/hwmon1/power1_label", "SVI2_P_Core\n");
        w(r, "sys/class/hwmon/hwmon1/power1_input", "20000000\n");
        w(r, "sys/class/hwmon/hwmon1/power2_label", "SVI2_P_SoC\n");
        w(r, "sys/class/hwmon/hwmon1/power2_input", "5500000\n");
        let s = discover(r).0.unwrap();
        assert_eq!((s.src(), s.instant_watts()), ("zenpower", Some(25.5)));

        w(r, "sys/class/hwmon/hwmon2/name", "amd_energy\n");
        w(r, "sys/class/hwmon/hwmon2/energy1_label", "Ecore000\n");
        w(r, "sys/class/hwmon/hwmon2/energy1_input", "1\n");
        w(r, "sys/class/hwmon/hwmon2/energy2_label", "Esocket0\n");
        w(r, "sys/class/hwmon/hwmon2/energy2_input", "123456789\n");
        match discover(r).0.unwrap() {
            PkgSource::Counter { energy, src } => {
                assert_eq!(src, "amd_energy");
                assert!(energy.path.ends_with("energy2_input"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn nothing_available() {
        let d = tempfile::tempdir().unwrap();
        cpuinfo(d.path(), "AuthenticAMD");
        let (s, p) = discover(d.path());
        assert!(s.is_none() && p.is_none());
    }
}
