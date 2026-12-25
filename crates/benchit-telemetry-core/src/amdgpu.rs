//! AMD GPU statistics from the `amdgpu` driver's sysfs/hwmon files (discrete cards and APU
//! iGPUs such as the Radeon 890M). No privileges, no libraries.
//!
//! For each `sys/class/drm/cardN` whose PCI device has vendor 0x1002 and driver `amdgpu`:
//!
//! | field | source |
//! |---|---|
//! | `util_pct` | `device/gpu_busy_percent` |
//! | `vram_used_mb` / `vram_total_mb` | `device/mem_info_vram_used` / `_total` (bytes) |
//! | `temp_c` | hwmon `temp*_input` labeled `edge` (else `temp1`) |
//! | `power_w` | hwmon `power1_average`, else `power1_input` (µW) |
//! | `power_limit_w` | hwmon `power1_cap` (µW) |
//! | `sm_mhz` / `mem_mhz` | hwmon `freq1_input` (sclk) / `freq2_input` (mclk) in Hz, else the `*` line of `pp_dpm_sclk` / `pp_dpm_mclk` |
//! | `fan_pct` | hwmon `pwm1` / `pwm1_max` |
use crate::model::Gpu;
use crate::sysfs::*;
use std::path::{Path, PathBuf};

/// One amdgpu device found in sysfs.
#[derive(Debug, Clone)]
pub struct AmdDevice {
    pub dev: PathBuf,
    pub hwmon: Option<PathBuf>,
    /// Integrated GPU (APU), decided by [`is_integrated`].
    pub integrated: bool,
}

/// PCI device IDs (vendor 0x1002) of AMD APU graphics: Raven, Picasso, Renoir, Lucienne, Cezanne,
/// Barcelo, Rembrandt (680M), Mendocino, Raphael, Phoenix and Phoenix2 (760M/780M), Strix Point
/// (880M/890M) and Strix Halo.
const APU_DEVICE_IDS: &[&str] = &[
    "0x15dd", "0x15d8", "0x1636", "0x164c", "0x1638", "0x15e7", "0x1681", "0x1506", "0x164e", "0x15bf", "0x15c8",
    "0x150e", "0x1586",
];

/// A VRAM carve-out up to this size, with no vendor file, still looks like an APU.
const APU_MAX_CARVEOUT: u64 = 4 << 30;

/// Decide whether the amdgpu device at `dev` is an APU's iGPU. Signals, in order:
///
/// 1. `mem_info_vram_vendor` names a memory maker: discrete (never overridden).
/// 2. `mem_info_vram_vendor` is empty or `unknown`: integrated.
/// 3. The PCI device ID is a known APU: integrated. Some kernels (Strix Point) have no
///    `mem_info_vram_vendor` at all.
/// 4. Otherwise integrated only if the CPU is AMD, VRAM is a small carve-out (4 GiB or less) and
///    the card has no PCIe link tuning file (`pp_dpm_pcie`, which dGPUs have).
///
/// A card that none of these identify as an APU is treated as discrete.
pub fn is_integrated(root: &Path, dev: &Path) -> bool {
    if let Some(v) = read_trim(dev.join("mem_info_vram_vendor")) {
        return v.is_empty() || v == "unknown";
    }
    if read_trim(dev.join("device")).is_some_and(|id| APU_DEVICE_IDS.contains(&id.to_lowercase().as_str())) {
        return true;
    }
    let amd_cpu = read(root.join("proc/cpuinfo"))
        .is_some_and(|c| c.lines().any(|l| l.starts_with("vendor_id") && l.contains("AuthenticAMD")));
    amd_cpu
        && read_u64(dev.join("mem_info_vram_total")).is_some_and(|t| t <= APU_MAX_CARVEOUT)
        && !dev.join("pp_dpm_pcie").exists()
}

fn first_hwmon(dev: &Path) -> Option<PathBuf> {
    hwmon_dirs(&dev.join("hwmon")).into_iter().find(|(n, _)| n == "amdgpu").map(|(_, d)| d)
}

/// All amdgpu devices under `root`, ordered by card number.
pub fn discover(root: &Path) -> Vec<AmdDevice> {
    numbered_dirs(&root.join("sys/class/drm"), "card")
        .into_iter()
        .filter_map(|(_, card)| {
            let dev = card.join("device");
            if read_trim(dev.join("vendor"))?.to_lowercase() != "0x1002" {
                return None;
            }
            if !read_trim(dev.join("class"))?.starts_with("0x03") {
                return None;
            }
            // a device without a bound driver symlink in a fixture still counts if it has the
            // amdgpu-only busy file; on a real system the driver link is authoritative
            let drv = link_name(dev.join("driver"));
            if drv.as_deref().map_or(!dev.join("gpu_busy_percent").exists(), |d| d != "amdgpu") {
                return None;
            }
            let integrated = is_integrated(root, &dev);
            Some(AmdDevice { hwmon: first_hwmon(&dev), dev, integrated })
        })
        .collect()
}

/// Current clock (MHz) from a `pp_dpm_*` table: the line ending in `*`, e.g. `1: 800Mhz *`.
pub fn parse_pp_dpm(s: &str) -> Option<f64> {
    let line = s.lines().find(|l| l.trim_end().ends_with('*'))?;
    let tok = line.split_whitespace().find(|t| t.to_lowercase().ends_with("mhz"))?;
    tok[..tok.len() - 3].parse().ok()
}

fn temp_edge(hw: &Path) -> Option<f64> {
    let inputs = hwmon_inputs(hw, "temp");
    let pick = inputs.iter().find(|(l, _)| l.eq_ignore_ascii_case("edge")).or_else(|| inputs.first())?;
    Some(round(read_u64(&pick.1)? as f64 / 1000.0, 1))
}

/// Package-wide power source file of this device (`power1_average`, else `power1_input`), µW.
pub fn power_path(d: &AmdDevice) -> Option<PathBuf> {
    let hw = d.hwmon.as_ref()?;
    ["power1_average", "power1_input"].iter().map(|f| hw.join(f)).find(|p| read_u64(p).is_some())
}

/// Read every amdgpu device. `idx_base` is the index given to the first one (NVIDIA GPUs come first).
pub fn read_all(root: &Path, idx_base: u32) -> Vec<Gpu> {
    discover(root)
        .into_iter()
        .enumerate()
        .map(|(i, d)| {
            let mb = |b: u64| round(b as f64 / 1048576.0, 0);
            let hw = d.hwmon.as_deref();
            let uw = |f: &str| hw.and_then(|h| read_u64(h.join(f))).map(|v| round(v as f64 / 1e6, 1));
            let hz = |f: &str| hw.and_then(|h| read_u64(h.join(f))).map(|v| round(v as f64 / 1e6, 0));
            let fan_pct = hw.and_then(|h| {
                let (v, max) = (read_u64(h.join("pwm1"))?, read_u64(h.join("pwm1_max")).unwrap_or(255));
                (max > 0).then(|| round(100.0 * v as f64 / max as f64, 0))
            });
            let name = read_trim(d.dev.join("product_name"))
                .filter(|n| !n.is_empty())
                .or_else(|| {
                    let (v, id) = (hex4(&read_trim(d.dev.join("vendor"))?), hex4(&read_trim(d.dev.join("device"))?));
                    Some(
                        pci_ids_name(root, &v, &id)
                            .map(|n| format!("AMD {n}"))
                            .unwrap_or_else(|| format!("AMD GPU ({v}:{id})")),
                    )
                })
                .unwrap_or_else(|| "AMD GPU".into());
            Gpu {
                idx: idx_base + i as u32,
                name,
                temp_c: hw.and_then(temp_edge),
                power_w: hw.and_then(|h| {
                    ["power1_average", "power1_input"]
                        .iter()
                        .find_map(|f| read_u64(h.join(f)))
                        .map(|v| round(v as f64 / 1e6, 1))
                }),
                power_limit_w: uw("power1_cap").filter(|v| *v > 0.0),
                util_pct: read_u64(d.dev.join("gpu_busy_percent")).map(|v| v as f64),
                vram_used_mb: read_u64(d.dev.join("mem_info_vram_used")).map(mb),
                vram_total_mb: read_u64(d.dev.join("mem_info_vram_total")).map(mb),
                sm_mhz: hz("freq1_input").or_else(|| parse_pp_dpm(&read(d.dev.join("pp_dpm_sclk"))?)),
                mem_mhz: hz("freq2_input").or_else(|| parse_pp_dpm(&read(d.dev.join("pp_dpm_mclk"))?)),
                fan_pct,
                pstate: None,
                clk_event_reasons: None,
                vendor: Some("amd".into()),
                integrated: Some(d.integrated),
            }
        })
        .collect()
}

#[cfg(all(test, unix))]
pub(crate) mod fixtures {
    use std::fs;
    use std::path::Path;

    pub fn w(root: &Path, rel: &str, c: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, c).unwrap();
    }

    /// An amdgpu card0 with a bound driver and an hwmon directory. `dgpu` adds a VRAM vendor.
    pub fn amd_card(root: &Path, dgpu: bool, power_file: &str, power_uw: &str) {
        amd_card_with(root, Some(if dgpu { "samsung" } else { "unknown" }), "0x150e", 2147483648, power_file, power_uw);
    }

    /// Like [`amd_card`], with control over the VRAM vendor file (`None` = file absent), the PCI
    /// device ID and `mem_info_vram_total`.
    pub fn amd_card_with(
        root: &Path,
        vram_vendor: Option<&str>,
        device_id: &str,
        vram_total: u64,
        power_file: &str,
        power_uw: &str,
    ) {
        let dev = root.join("sys/devices/pci0000:00/0000:c4:00.0");
        fs::create_dir_all(dev.join("hwmon/hwmon7")).unwrap();
        fs::create_dir_all(root.join("sys/bus/pci/drivers/amdgpu")).unwrap();
        std::os::unix::fs::symlink(root.join("sys/bus/pci/drivers/amdgpu"), dev.join("driver")).unwrap();
        fs::create_dir_all(root.join("sys/class/drm/card0")).unwrap();
        std::os::unix::fs::symlink(&dev, root.join("sys/class/drm/card0/device")).unwrap();
        // connector entries must never be mistaken for cards
        fs::create_dir_all(root.join("sys/class/drm/card0-eDP-1")).unwrap();
        w(&dev, "vendor", "0x1002\n");
        w(&dev, "device", &format!("{device_id}\n"));
        w(&dev, "class", "0x030000\n");
        w(&dev, "gpu_busy_percent", "37\n");
        w(&dev, "mem_info_vram_used", "536870912\n");
        w(&dev, "mem_info_vram_total", &format!("{vram_total}\n"));
        if let Some(v) = vram_vendor {
            w(&dev, "mem_info_vram_vendor", &format!("{v}\n"));
        }
        let hw = dev.join("hwmon/hwmon7");
        w(&hw, "name", "amdgpu\n");
        w(&hw, "temp1_label", "edge\n");
        w(&hw, "temp1_input", "52000\n");
        w(&hw, power_file, power_uw);
        w(&hw, "power1_cap", "54000000\n");
        w(&hw, "freq1_input", "1800000000\n");
        w(&hw, "freq2_input", "1000000000\n");
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::fixtures::*;
    use super::*;

    #[test]
    fn apu_card_values() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        amd_card(r, false, "power1_average", "28500000\n");
        w(
            r,
            "usr/share/hwdata/pci.ids",
            "1002  Advanced Micro Devices, Inc. [AMD/ATI]\n\t150e  Strix [Radeon 880M / 890M]\n",
        );
        let g = read_all(r, 1);
        assert_eq!(g.len(), 1, "connector directories are not cards");
        let g = &g[0];
        assert_eq!(g.idx, 1);
        assert_eq!(g.name, "AMD Strix [Radeon 880M / 890M]");
        assert_eq!(g.temp_c, Some(52.0));
        assert_eq!(g.power_w, Some(28.5));
        assert_eq!(g.power_limit_w, Some(54.0));
        assert_eq!(g.util_pct, Some(37.0));
        assert_eq!((g.vram_used_mb, g.vram_total_mb), (Some(512.0), Some(2048.0)));
        assert_eq!((g.sm_mhz, g.mem_mhz), (Some(1800.0), Some(1000.0)));
        assert_eq!((g.vendor.as_deref(), g.integrated), (Some("amd"), Some(true)));
        assert_eq!(g.fan_pct, None);
    }

    /// Strix Point as seen on a real machine: no `mem_info_vram_vendor`, a 2 GiB carve-out,
    /// `power1_input` and `power1_average` both present (53 W is the whole socket).
    #[test]
    fn strix_point_without_vram_vendor_is_integrated() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        amd_card_with(r, None, "0x150e", 2147483648, "power1_average", "53000000\n");
        let hw = r.join("sys/devices/pci0000:00/0000:c4:00.0/hwmon/hwmon7");
        w(&hw, "power1_input", "53000000\n");
        assert!(!r.join("sys/devices/pci0000:00/0000:c4:00.0/mem_info_vram_vendor").exists());
        let g = &read_all(r, 1)[0];
        assert_eq!(g.integrated, Some(true));
        assert_eq!(g.power_w, Some(53.0));
    }

    #[test]
    fn integrated_detection_signals() {
        let det = |vendor: Option<&str>, id: &str, total: u64, cpu: &str, extra: &[&str]| {
            let d = tempfile::tempdir().unwrap();
            let r = d.path();
            amd_card_with(r, vendor, id, total, "power1_average", "1000000\n");
            let dev = r.join("sys/devices/pci0000:00/0000:c4:00.0");
            for f in extra {
                w(&dev, f, "x\n");
            }
            w(r, "proc/cpuinfo", &format!("vendor_id\t: {cpu}\n"));
            read_all(r, 0)[0].integrated
        };
        let (gib, amd) = (1u64 << 30, "AuthenticAMD");
        // dGPU controls: a memory maker always wins, even for an APU device ID or a tiny size
        assert_eq!(det(Some("samsung"), "0x73ff", 8 * gib, amd, &[]), Some(false));
        assert_eq!(det(Some("micron"), "0x150e", 2 * gib, amd, &[]), Some(false));
        // no vendor file: dGPU with big VRAM, an unknown ID and a PCIe table stays discrete
        assert_eq!(det(None, "0x73ff", 8 * gib, amd, &["pp_dpm_pcie"]), Some(false));
        assert_eq!(det(None, "0x73ff", 8 * gib, amd, &[]), Some(false), "large VRAM is not a carve-out");
        assert_eq!(det(None, "0x7422", 4 * gib, amd, &["pp_dpm_pcie"]), Some(false), "small dGPU with a PCIe table");
        // no vendor file, unknown ID: small carve-out on an AMD CPU, no PCIe table
        assert_eq!(det(None, "0x9999", 512 << 20, amd, &[]), Some(true));
        assert_eq!(det(None, "0x9999", 512 << 20, "GenuineIntel", &[]), Some(false));
        // known APU IDs, with and without a vendor file
        assert_eq!(det(None, "0x1681", 512 << 20, amd, &["pp_dpm_pcie"]), Some(true));
        assert_eq!(det(Some("unknown"), "0x9999", 2 * gib, amd, &[]), Some(true));
        assert_eq!(det(Some(""), "0x9999", 2 * gib, amd, &[]), Some(true));
    }

    #[test]
    fn discrete_card_and_power1_input_fallback() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        amd_card(r, true, "power1_input", "100000000\n");
        let g = read_all(r, 0);
        assert_eq!(g[0].power_w, Some(100.0));
        assert_eq!(g[0].integrated, Some(false));
        assert_eq!(g[0].name, "AMD GPU (1002:150e)", "no pci.ids: fall back to the ids");
    }

    #[test]
    fn clocks_fall_back_to_pp_dpm_and_missing_files_stay_none() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        amd_card(r, false, "power1_average", "1000000\n");
        let hw = r.join("sys/devices/pci0000:00/0000:c4:00.0/hwmon/hwmon7");
        std::fs::remove_file(hw.join("freq1_input")).unwrap();
        std::fs::remove_file(hw.join("freq2_input")).unwrap();
        std::fs::remove_file(hw.join("temp1_input")).unwrap();
        let dev = r.join("sys/devices/pci0000:00/0000:c4:00.0");
        w(&dev, "pp_dpm_sclk", "0: 600Mhz \n1: 1800Mhz *\n2: 2900Mhz \n");
        let g = &read_all(r, 0)[0];
        assert_eq!(g.sm_mhz, Some(1800.0));
        assert_eq!(g.mem_mhz, None);
        assert_eq!(g.temp_c, None);
        assert_eq!(parse_pp_dpm("0: 1Mhz\n"), None);
    }

    #[test]
    fn absent_and_non_amd() {
        let d = tempfile::tempdir().unwrap();
        assert!(read_all(d.path(), 0).is_empty());
        // an NVIDIA card is not ours
        let dev = d.path().join("sys/devices/pci/0000:01:00.0");
        w(&dev, "vendor", "0x10de\n");
        w(&dev, "class", "0x030000\n");
        std::fs::create_dir_all(d.path().join("sys/class/drm/card0")).unwrap();
        std::os::unix::fs::symlink(&dev, d.path().join("sys/class/drm/card0/device")).unwrap();
        assert!(read_all(d.path(), 0).is_empty());
    }
}
