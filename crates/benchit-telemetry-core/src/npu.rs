//! NPU (neural processing unit) statistics from `/sys/class/accel`.
//!
//! Only what each kernel driver exposes is reported; every other field stays `None`.
//!
//! * **`intel_vpu`** (Intel Core Ultra NPU) publishes, in the PCI device directory:
//!   `npu_busy_time_us` (cumulative busy time, turned into a busy % over the sampling
//!   interval), `npu_current_frequency_mhz`, `npu_max_frequency_mhz` and
//!   `npu_memory_utilization` (bytes). It has no power or temperature sensor.
//! * **`amdxdna`** (AMD XDNA, Ryzen AI) publishes `vbnv` (name), `device_type` and
//!   `fw_version` and standard runtime-PM state. There is no utilization, frequency or power
//!   attribute in sysfs. If debugfs happens to be readable (normally root only), the current
//!   NPU clock is taken from the active `[npuclk,hclk]` pair of `accel/*/dpm_level`.
use crate::model::Npu;
use crate::sysfs::*;
use std::path::{Path, PathBuf};

/// One reading: the NPU plus its raw cumulative busy counter (µs), if the driver has one.
#[derive(Debug, Clone, PartialEq)]
pub struct NpuReading {
    pub npu: Npu,
    pub busy_us: Option<u64>,
}

/// Active NPU clock (MHz) from an `amdxdna` `dpm_level` line such as
/// `400,800 600,1024 [847,1600]`: the bracketed pair is `[npu clock, host clock]`.
pub fn parse_dpm_level(s: &str) -> Option<f64> {
    let inner = s.split_once('[')?.1.split_once(']')?.0;
    inner.split(',').next()?.trim().parse().ok()
}

fn name_from_pci(root: &Path, dev: &Path, fallback: &str) -> String {
    let (Some(v), Some(d)) = (read_trim(dev.join("vendor")), read_trim(dev.join("device"))) else {
        return fallback.to_string();
    };
    let (v, d) = (hex4(&v), hex4(&d));
    pci_ids_name(root, &v, &d).unwrap_or_else(|| format!("{fallback} ({v}:{d})"))
}

fn driver_of(dev: &Path) -> Option<String> {
    link_name(dev.join("driver")).or_else(|| {
        read(dev.join("uevent"))?.lines().find_map(|l| l.strip_prefix("DRIVER=").map(|d| d.trim().to_string()))
    })
}

fn amdxdna_clock(root: &Path, idx: u32, dev: &Path) -> Option<f64> {
    let base = root.join("sys/kernel/debug/accel");
    let bdf = std::fs::canonicalize(dev)
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
        .unwrap_or_default();
    let dirs: Vec<PathBuf> = std::fs::read_dir(&base).ok()?.flatten().map(|e| e.path()).collect();
    let pick = dirs
        .iter()
        .find(|d| d.file_name().is_some_and(|n| n.to_string_lossy() == bdf || n.to_string_lossy() == idx.to_string()))
        .or(if dirs.len() == 1 { dirs.first() } else { None })?;
    parse_dpm_level(&read(pick.join("dpm_level"))?)
}

/// All supported NPUs found under `root`. Empty when the host has none.
pub fn read_all(root: &Path) -> Vec<NpuReading> {
    let mut out = Vec::new();
    for (idx, acc) in numbered_dirs(&root.join("sys/class/accel"), "accel") {
        let dev = acc.join("device");
        let state = read_trim(dev.join("power/runtime_status")).filter(|s| !s.is_empty());
        match driver_of(&dev).as_deref() {
            Some("intel_vpu") => {
                let busy_us = read_u64(dev.join("npu_busy_time_us"));
                let mb = |b: u64| round(b as f64 / 1048576.0, 1);
                out.push(NpuReading {
                    npu: Npu {
                        idx,
                        driver: "intel_vpu".into(),
                        name: name_from_pci(root, &dev, "Intel NPU"),
                        state,
                        busy_pct: None, // derived from the counter between two samples
                        mhz: read_u64(dev.join("npu_current_frequency_mhz")).map(|v| v as f64),
                        max_mhz: read_u64(dev.join("npu_max_frequency_mhz")).map(|v| v as f64),
                        power_w: None,
                        mem_used_mb: read_u64(dev.join("npu_memory_utilization")).map(mb),
                        fw_version: None,
                    },
                    busy_us,
                });
            }
            Some("amdxdna") => {
                // the attribute group sits on the accel device; older layouts put it on the PCI device
                let attr =
                    |n: &str| read_trim(acc.join(n)).or_else(|| read_trim(dev.join(n))).filter(|s| !s.is_empty());
                out.push(NpuReading {
                    npu: Npu {
                        idx,
                        driver: "amdxdna".into(),
                        name: attr("vbnv").unwrap_or_else(|| name_from_pci(root, &dev, "AMD NPU")),
                        state,
                        busy_pct: None,
                        mhz: amdxdna_clock(root, idx, &dev),
                        max_mhz: None,
                        power_w: None,
                        mem_used_mb: None,
                        fw_version: attr("fw_version"),
                    },
                    busy_us: None,
                });
            }
            _ => {}
        }
    }
    out
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;

    fn w(root: &Path, rel: &str, c: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, c).unwrap();
    }

    /// accelN -> device (PCI dir with a driver symlink), like a real tree.
    fn accel(root: &Path, n: u32, bdf: &str, driver: &str) -> PathBuf {
        let dev = root.join(format!("sys/devices/pci0000:00/{bdf}"));
        fs::create_dir_all(dev.join(format!("accel/accel{n}"))).unwrap();
        fs::create_dir_all(root.join(format!("sys/bus/pci/drivers/{driver}"))).unwrap();
        std::os::unix::fs::symlink(root.join(format!("sys/bus/pci/drivers/{driver}")), dev.join("driver")).unwrap();
        fs::create_dir_all(root.join("sys/class/accel")).unwrap();
        std::os::unix::fs::symlink(dev.join(format!("accel/accel{n}")), root.join(format!("sys/class/accel/accel{n}")))
            .unwrap();
        std::os::unix::fs::symlink(&dev, dev.join(format!("accel/accel{n}/device"))).unwrap();
        dev
    }

    #[test]
    fn intel_vpu_fields() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        let dev = accel(r, 0, "0000:00:0b.0", "intel_vpu");
        w(&dev, "vendor", "0x8086\n");
        w(&dev, "device", "0xad1d\n");
        w(&dev, "power/runtime_status", "active\n");
        w(&dev, "npu_busy_time_us", "123456\n");
        w(&dev, "npu_current_frequency_mhz", "800\n");
        w(&dev, "npu_max_frequency_mhz", "1600\n");
        w(&dev, "npu_memory_utilization", "68722688\n");
        w(r, "usr/share/hwdata/pci.ids", "8086  Intel Corporation\n\tad1d  Arrow Lake NPU\n\tad1e  Other\n");
        let v = read_all(r);
        assert_eq!(v.len(), 1);
        let n = &v[0].npu;
        assert_eq!((n.idx, n.driver.as_str(), n.name.as_str()), (0, "intel_vpu", "Arrow Lake NPU"));
        assert_eq!(n.state.as_deref(), Some("active"));
        assert_eq!((n.mhz, n.max_mhz, n.mem_used_mb), (Some(800.0), Some(1600.0), Some(65.5)));
        assert_eq!(n.power_w, None, "the driver has no power sensor");
        assert_eq!(v[0].busy_us, Some(123_456));
    }

    #[test]
    fn intel_vpu_without_pci_ids_uses_generic_name() {
        let d = tempfile::tempdir().unwrap();
        let dev = accel(d.path(), 1, "0000:00:0b.0", "intel_vpu");
        w(&dev, "vendor", "0x8086\n");
        w(&dev, "device", "0xad1d\n");
        let v = read_all(d.path());
        assert_eq!(v[0].npu.name, "Intel NPU (8086:ad1d)");
        assert_eq!(v[0].npu.idx, 1);
        assert_eq!(v[0].npu.mhz, None, "missing attributes stay None");
    }

    #[test]
    fn amdxdna_exposes_only_identity_and_state() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        let dev = accel(r, 0, "0000:c4:00.1", "amdxdna");
        w(&dev, "accel/accel0/vbnv", "RyzenAI-npu4\n");
        w(&dev, "accel/accel0/fw_version", "1.1.2.65\n");
        w(&dev, "accel/accel0/device_type", "6\n");
        w(&dev, "power/runtime_status", "suspended\n");
        let v = read_all(r);
        let n = &v[0].npu;
        assert_eq!(
            (n.driver.as_str(), n.name.as_str(), n.fw_version.as_deref()),
            ("amdxdna", "RyzenAI-npu4", Some("1.1.2.65"))
        );
        assert_eq!(n.state.as_deref(), Some("suspended"));
        assert_eq!((n.busy_pct, n.mhz, n.power_w), (None, None, None));
        assert_eq!(v[0].busy_us, None);
    }

    #[test]
    fn amdxdna_clock_from_readable_debugfs() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        let dev = accel(r, 0, "0000:c4:00.1", "amdxdna");
        w(&dev, "accel/accel0/vbnv", "RyzenAI-npu4\n");
        w(r, "sys/kernel/debug/accel/0000:c4:00.1/dpm_level", "396,792 600,1024 [847,1600]\n");
        assert_eq!(read_all(r)[0].npu.mhz, Some(847.0));
        assert_eq!(parse_dpm_level("nothing here"), None);
        assert_eq!(parse_dpm_level("[400,800] 600,1024"), Some(400.0));
    }

    #[test]
    fn unknown_driver_and_absent() {
        let d = tempfile::tempdir().unwrap();
        assert!(read_all(d.path()).is_empty());
        accel(d.path(), 0, "0000:01:00.0", "habanalabs");
        assert!(read_all(d.path()).is_empty(), "drivers we cannot interpret are skipped silently");
    }
}
