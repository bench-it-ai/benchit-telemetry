//! NVMe drive temperatures.
//!
//! Primary source: the kernel's `nvme` hwmon device (`/sys/class/hwmon/hwmon*/name == nvme`),
//! whose `temp1` is the *Composite* temperature and `temp2..` are the individual sensors
//! (`Sensor 1`, ...). It is world-readable and needs no privileges.
//!
//! Fallback: some kernels are built without `CONFIG_NVME_HWMON`. For controllers that have no
//! hwmon device, the SMART / Health log page (log id 0x02) is read with an admin passthrough
//! ioctl on `/dev/nvmeN`. That normally needs root; when the device cannot be opened the
//! controller is skipped silently and never retried.
use crate::model::{Nvme, NvmeSensor};
use crate::sysfs::*;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

fn temp_c(path: &Path) -> Option<f64> {
    let milli = read_trim(path)?.parse::<i64>().ok()?;
    let c = round(milli as f64 / 1000.0, 1);
    (-100.0..=300.0).contains(&c).then_some(c)
}

/// Controller name behind an nvme hwmon directory (`device -> .../nvme0`), or the hwmon name.
fn controller_name(hwmon: &Path) -> String {
    link_name(hwmon.join("device"))
        .filter(|n| n.starts_with("nvme"))
        .or_else(|| hwmon.file_name().map(|n| n.to_string_lossy().to_string()))
        .unwrap_or_else(|| "nvme".into())
}

/// Drives that expose temperatures through hwmon. Drives without any usable reading are omitted.
pub fn read_hwmon(root: &Path) -> Vec<Nvme> {
    let mut out = Vec::new();
    for (name, dir) in hwmon_dirs(&root.join("sys/class/hwmon")) {
        if name != "nvme" {
            continue;
        }
        let mut composite = None;
        let mut sensors = Vec::new();
        for (i, (label, p)) in hwmon_inputs(&dir, "temp").into_iter().enumerate() {
            let Some(t) = temp_c(&p) else { continue };
            if label.eq_ignore_ascii_case("composite") || (i == 0 && composite.is_none() && label == "temp1") {
                composite = Some(t);
            } else {
                sensors.push(NvmeSensor { label, temp_c: t });
            }
        }
        if composite.is_none() && sensors.is_empty() {
            continue;
        }
        let ctrl = controller_name(&dir);
        let model = read_trim(dir.join("device/model")).filter(|m| !m.is_empty());
        out.push(Nvme { name: ctrl, model, composite_c: composite, sensors, source: "hwmon".into() });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Parse a 512-byte NVMe SMART / Health information log: composite temperature at bytes 1..3
/// and up to eight temperature sensors at byte 200 onwards, all little-endian Kelvin
/// (0 = not implemented).
pub fn parse_smart_log(buf: &[u8]) -> Option<(Option<f64>, Vec<NvmeSensor>)> {
    if buf.len() < 216 {
        return None;
    }
    let kelvin = |lo: usize| -> Option<f64> {
        let k = u16::from_le_bytes([buf[lo], buf[lo + 1]]);
        (k > 0).then(|| round(f64::from(k) - 273.15, 2))
    };
    let composite = kelvin(1);
    let sensors: Vec<NvmeSensor> = (0..8)
        .filter_map(|i| Some(NvmeSensor { label: format!("Sensor {}", i + 1), temp_c: kelvin(200 + 2 * i)? }))
        .collect();
    (composite.is_some() || !sensors.is_empty()).then_some((composite, sensors))
}

/// Read the SMART log of `/dev/<ctrl>` through `NVME_IOCTL_ADMIN_CMD`. `None` on any failure
/// (typically EACCES without root).
#[cfg(unix)]
fn smart_ioctl(dev: &Path) -> Option<Vec<u8>> {
    use std::os::fd::AsRawFd;
    #[repr(C)]
    #[derive(Default)]
    struct AdminCmd {
        opcode: u8,
        flags: u8,
        rsvd1: u16,
        nsid: u32,
        cdw2: u32,
        cdw3: u32,
        metadata: u64,
        addr: u64,
        metadata_len: u32,
        data_len: u32,
        cdw10: u32,
        cdw11: u32,
        cdw12: u32,
        cdw13: u32,
        cdw14: u32,
        cdw15: u32,
        timeout_ms: u32,
        result: u32,
    }
    const _: () = assert!(std::mem::size_of::<AdminCmd>() == 72);
    // _IOWR('N', 0x41, struct nvme_admin_cmd) with a 72-byte struct
    const NVME_IOCTL_ADMIN_CMD: u64 = 0xC048_4E41;
    let f = std::fs::OpenOptions::new().read(true).open(dev).ok()?;
    let mut buf = vec![0u8; 512];
    let mut cmd = AdminCmd {
        opcode: 0x02, // Get Log Page
        nsid: 0xffff_ffff,
        addr: buf.as_mut_ptr() as u64,
        data_len: 512,
        cdw10: (127 << 16) | 0x02, // 128 dwords, log id 2 (SMART / Health)
        timeout_ms: 1000,
        ..Default::default()
    };
    // SAFETY: `cmd` matches the kernel's struct nvme_admin_cmd (72 bytes, checked above) and is
    // passed mutably because the ioctl is _IOWR (the kernel writes `result` back); `addr` points
    // at a live 512-byte buffer for the whole call; the fd stays open until the ioctl returns.
    let rc = unsafe { libc::ioctl(f.as_raw_fd(), NVME_IOCTL_ADMIN_CMD as _, &mut cmd as *mut AdminCmd) };
    (rc == 0).then_some(buf)
}

/// No NVMe pass-through off Linux; the controller temperatures stay unreported.
#[cfg(not(unix))]
fn smart_ioctl(_dev: &Path) -> Option<Vec<u8>> {
    None
}

/// Stateful NVMe reader: hwmon first, SMART ioctl for controllers without hwmon.
pub struct NvmeSource {
    root: PathBuf,
    /// Controllers whose SMART ioctl failed once; never retried.
    smart_dead: HashSet<String>,
}

impl NvmeSource {
    pub fn new(root: PathBuf) -> Self {
        Self { root, smart_dead: HashSet::new() }
    }

    pub fn poll(&mut self) -> Vec<Nvme> {
        let mut out = read_hwmon(&self.root);
        // Only the real system has device nodes; fixture roots never trigger an ioctl.
        if self.root == Path::new("/") {
            let have: HashSet<String> = out.iter().map(|d| d.name.clone()).collect();
            let ctrls = numbered_dirs(&self.root.join("sys/class/nvme"), "nvme");
            for (n, dir) in ctrls {
                let name = format!("nvme{n}");
                if have.contains(&name) || self.smart_dead.contains(&name) {
                    continue;
                }
                match smart_ioctl(&PathBuf::from(format!("/dev/{name}"))).as_deref().and_then(parse_smart_log) {
                    Some((composite, sensors)) => out.push(Nvme {
                        name,
                        model: read_trim(dir.join("model")).filter(|m| !m.is_empty()),
                        composite_c: composite,
                        sensors,
                        source: "smart-log".into(),
                    }),
                    None => {
                        self.smart_dead.insert(name);
                    }
                }
            }
            out.sort_by(|a, b| a.name.cmp(&b.name));
        }
        out
    }
}

/// Hottest composite temperature across drives (falls back to the hottest sensor for a drive
/// without a composite value).
pub fn hottest(drives: &[Nvme]) -> Option<f64> {
    drives
        .iter()
        .filter_map(|d| d.composite_c.or_else(|| d.sensors.iter().map(|s| s.temp_c).reduce(f64::max)))
        .reduce(f64::max)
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

    #[test]
    fn hwmon_composite_and_sensors() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        w(r, "sys/devices/pci0/nvme/nvme0/model", "Test SSD 1TB\n");
        fs::create_dir_all(r.join("sys/class/hwmon/hwmon3")).unwrap();
        std::os::unix::fs::symlink(r.join("sys/devices/pci0/nvme/nvme0"), r.join("sys/class/hwmon/hwmon3/device"))
            .unwrap();
        w(r, "sys/class/hwmon/hwmon3/name", "nvme\n");
        w(r, "sys/class/hwmon/hwmon3/temp1_label", "Composite\n");
        w(r, "sys/class/hwmon/hwmon3/temp1_input", "41800\n");
        w(r, "sys/class/hwmon/hwmon3/temp2_label", "Sensor 1\n");
        w(r, "sys/class/hwmon/hwmon3/temp2_input", "43000\n");
        w(r, "sys/class/hwmon/hwmon3/temp3_label", "Sensor 2\n");
        w(r, "sys/class/hwmon/hwmon3/temp3_input", "38000\n");
        // an unrelated hwmon device is ignored
        w(r, "sys/class/hwmon/hwmon0/name", "coretemp\n");
        w(r, "sys/class/hwmon/hwmon0/temp1_input", "60000\n");
        let v = read_hwmon(r);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].name, "nvme0");
        assert_eq!(v[0].model.as_deref(), Some("Test SSD 1TB"));
        assert_eq!(v[0].composite_c, Some(41.8));
        assert_eq!(v[0].sensors.len(), 2);
        assert_eq!(v[0].sensors[0], NvmeSensor { label: "Sensor 1".into(), temp_c: 43.0 });
        assert_eq!(v[0].source, "hwmon");
        assert_eq!(hottest(&v), Some(41.8));
    }

    #[test]
    fn two_drives_and_unlabeled_temp1() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        for (h, t) in [("hwmon1", "30000"), ("hwmon2", "50000")] {
            w(r, &format!("sys/class/hwmon/{h}/name"), "nvme\n");
            w(r, &format!("sys/class/hwmon/{h}/temp1_input"), &format!("{t}\n"));
        }
        let v = read_hwmon(r);
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].composite_c, Some(30.0));
        assert_eq!(hottest(&v), Some(50.0));
    }

    #[test]
    fn absent_is_empty() {
        let d = tempfile::tempdir().unwrap();
        assert!(read_hwmon(d.path()).is_empty());
        w(d.path(), "sys/class/hwmon/hwmon0/name", "coretemp\n");
        assert!(read_hwmon(d.path()).is_empty());
        assert_eq!(hottest(&[]), None);
        assert!(NvmeSource::new(d.path().to_path_buf()).poll().is_empty());
    }

    #[test]
    fn broken_values_are_skipped() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        w(r, "sys/class/hwmon/hwmon1/name", "nvme\n");
        w(r, "sys/class/hwmon/hwmon1/temp1_label", "Composite\n");
        w(r, "sys/class/hwmon/hwmon1/temp1_input", "garbage\n");
        assert!(read_hwmon(r).is_empty());
    }

    #[test]
    fn smart_log_parsing() {
        let mut b = vec![0u8; 512];
        let k = |kelvin: u16| kelvin.to_le_bytes();
        b[1..3].copy_from_slice(&k(318)); // 44.85 C
        b[200..202].copy_from_slice(&k(320)); // 46.85 C
        b[204..206].copy_from_slice(&k(313)); // sensor 3 (39.85 C); sensor 2 is 0 = not implemented
        let (c, s) = parse_smart_log(&b).unwrap();
        assert_eq!(c, Some(44.85));
        assert_eq!(
            s.iter().map(|x| (x.label.as_str(), x.temp_c)).collect::<Vec<_>>(),
            [("Sensor 1", 46.85), ("Sensor 3", 39.85)]
        );
        assert!(parse_smart_log(&[0u8; 512]).is_none());
        assert!(parse_smart_log(&[0u8; 8]).is_none());
    }
}
