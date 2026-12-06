//! Small helpers for reading `/sys` files. Every read is optional: a missing, unreadable or
//! malformed file is `None`, never an error or a log line.
use std::fs;
use std::path::{Path, PathBuf};

pub(crate) fn read(p: impl AsRef<Path>) -> Option<String> {
    fs::read_to_string(p).ok()
}

pub(crate) fn read_trim(p: impl AsRef<Path>) -> Option<String> {
    read(p).map(|s| s.trim().to_string())
}

pub(crate) fn read_u64(p: impl AsRef<Path>) -> Option<u64> {
    read_trim(p)?.parse().ok()
}

pub(crate) fn round(v: f64, nd: i32) -> f64 {
    let m = 10f64.powi(nd);
    (v * m).round() / m
}

/// Last path component of the symlink `p` (e.g. `device/driver` -> `amdgpu`).
pub(crate) fn link_name(p: impl AsRef<Path>) -> Option<String> {
    fs::read_link(p).ok()?.file_name().map(|n| n.to_string_lossy().to_string())
}

/// Sub-directories of `dir` (following symlinks) whose name starts with `prefix` followed by
/// digits, sorted by that number. Entries such as `card0-eDP-1` do not match.
pub(crate) fn numbered_dirs(dir: &Path, prefix: &str) -> Vec<(u32, PathBuf)> {
    let mut v: Vec<(u32, PathBuf)> = fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    let n = e.file_name().to_string_lossy().to_string();
                    let num = n.strip_prefix(prefix)?;
                    if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
                        return None;
                    }
                    Some((num.parse().ok()?, e.path()))
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

/// `(label, path)` of every `<prefix>N_input` file in a hwmon directory, in numeric order of N.
/// The label comes from `<prefix>N_label` and defaults to `<prefix>N`.
pub(crate) fn hwmon_inputs(dir: &Path, prefix: &str) -> Vec<(String, PathBuf)> {
    let mut v: Vec<(u32, String, PathBuf)> = fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    let n = e.file_name().to_string_lossy().to_string();
                    let num = n.strip_prefix(prefix)?.strip_suffix("_input")?;
                    let k: u32 = num.parse().ok()?;
                    let base = format!("{prefix}{k}");
                    let label = read_trim(dir.join(format!("{base}_label"))).unwrap_or(base);
                    Some((k, label, e.path()))
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort_by_key(|x| x.0);
    v.into_iter().map(|(_, l, p)| (l, p)).collect()
}

/// `(name, dir)` of every `hwmon*` directory under `class_hwmon` (`sys/class/hwmon`) that has a
/// `name` file, in numeric order.
pub(crate) fn hwmon_dirs(class_hwmon: &Path) -> Vec<(String, PathBuf)> {
    numbered_dirs(class_hwmon, "hwmon").into_iter().filter_map(|(_, d)| Some((read_trim(d.join("name"))?, d))).collect()
}

/// Device name from a `pci.ids` database under `root` (`usr/share/hwdata/pci.ids` or
/// `usr/share/misc/pci.ids`). `vendor` and `device` are 4-digit lowercase hex, e.g. `1002`, `150e`.
pub(crate) fn pci_ids_name(root: &Path, vendor: &str, device: &str) -> Option<String> {
    let txt = ["usr/share/hwdata/pci.ids", "usr/share/misc/pci.ids", "usr/share/pci.ids"]
        .iter()
        .find_map(|p| read(root.join(p)))?;
    let mut in_vendor = false;
    for line in txt.lines() {
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        if !line.starts_with('\t') {
            in_vendor = line.get(..4).is_some_and(|v| v.eq_ignore_ascii_case(vendor));
            continue;
        }
        if in_vendor && !line.starts_with("\t\t") {
            let l = &line[1..];
            if l.get(..4).is_some_and(|d| d.eq_ignore_ascii_case(device)) {
                return Some(l.get(4..)?.trim().to_string()).filter(|n| !n.is_empty());
            }
        }
    }
    None
}

/// `0x1002` -> `1002`.
pub(crate) fn hex4(s: &str) -> String {
    s.trim().trim_start_matches("0x").to_lowercase()
}
