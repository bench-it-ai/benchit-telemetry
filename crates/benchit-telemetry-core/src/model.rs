//! Data model shared by the collector, the store, the API and the panel feed.
use serde::{Deserialize, Serialize};

/// One point-in-time reading of the whole machine. Rates (`*_mbs`, `*_s`, `util_pct`, power
/// derived from energy counters) are averaged over the interval since the previous reading.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Snapshot {
    /// Unix time in seconds.
    pub ts: i64,
    /// Short hostname.
    pub host: String,
    pub cpu: Cpu,
    pub mem: Mem,
    pub disk: Disk,
    pub net: Net,
    pub gpus: Vec<Gpu>,
    /// NVMe drives with at least one temperature reading. Absent (empty) when the host exposes none.
    #[serde(default)]
    pub nvme: Vec<Nvme>,
    /// Hottest NVMe composite temperature (°C) across drives; `None` when no drive reports one.
    #[serde(default)]
    pub nvme_temp_c: Option<f64>,
    /// NPUs (Intel `intel_vpu`, AMD `amdxdna`). Empty when the host has none.
    #[serde(default)]
    pub npus: Vec<Npu>,
    /// Sum of GPU board power (W).
    pub gpu_total_w: Option<f64>,
    /// GPU board power + CPU package power (W); GPU-only when RAPL is unreadable.
    pub est_total_w: Option<f64>,
    pub battery: Option<Battery>,
    pub fans: Vec<Fan>,
    /// Largest process by resident memory, formatted `"<rss MiB>:<comm>"`.
    pub top_proc: Option<String>,
    pub uptime_s: Option<f64>,
    /// Warning flags such as `WARN_CPU_TEMP`.
    pub flags: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Cpu {
    pub model: Option<String>,
    /// Primary temperature: AMD Tctl, Intel package, or vendor WMI CPU sensor.
    pub temp_c: Option<f64>,
    /// Secondary temperature: AMD Tccd1 or hottest Intel core.
    pub temp2_c: Option<f64>,
    /// Tertiary temperature: AMD Tccd2.
    pub temp3_c: Option<f64>,
    pub util_pct: Option<f64>,
    pub mhz: Option<f64>,
    pub load1: Option<f64>,
    pub load5: Option<f64>,
    pub load15: Option<f64>,
    pub threads: usize,
    /// CPU package power (W); `None` when no readable source exists (see `pkg_src`).
    pub pkg_w: Option<f64>,
    /// Where `pkg_w` came from: `powercap-rapl`, `amd_energy`, `zenpower` or `amdgpu-socket`
    /// (APU socket power from the integrated GPU's hwmon, i.e. CPU + iGPU together).
    #[serde(default)]
    pub pkg_src: Option<String>,
    /// RAPL psys/platform power (W), mostly on laptops.
    pub platform_w: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Mem {
    pub total_mb: Option<f64>,
    pub avail_mb: Option<f64>,
    pub used_pct: Option<f64>,
    pub swap_total_mb: Option<f64>,
    pub swap_used_mb: Option<f64>,
    pub majflt_s: Option<f64>,
    pub swpin_s: Option<f64>,
    pub swpout_s: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Disk {
    pub read_mbs: Option<f64>,
    pub write_mbs: Option<f64>,
    /// Busy time of the busiest physical disk.
    pub busy_pct: Option<f64>,
    pub filesystems: Vec<Filesystem>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Filesystem {
    /// `"root"` or `"home"`.
    pub role: String,
    pub path: String,
    pub used_gb: f64,
    pub total_gb: f64,
    pub used_pct: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Net {
    pub rx_mbs: Option<f64>,
    pub tx_mbs: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Gpu {
    pub idx: u32,
    pub name: String,
    pub temp_c: Option<f64>,
    pub power_w: Option<f64>,
    pub power_limit_w: Option<f64>,
    pub util_pct: Option<f64>,
    pub vram_used_mb: Option<f64>,
    pub vram_total_mb: Option<f64>,
    pub sm_mhz: Option<f64>,
    pub mem_mhz: Option<f64>,
    pub fan_pct: Option<f64>,
    pub pstate: Option<String>,
    /// `clocks_event_reasons.active` bitmask as reported by nvidia-smi (hex string).
    pub clk_event_reasons: Option<String>,
    /// `nvidia` or `amd` (absent for rows written before this field existed).
    #[serde(default)]
    pub vendor: Option<String>,
    /// True for an iGPU/APU graphics block. Its hwmon power is the CPU socket power, so it is left
    /// out of `gpu_total_w`.
    #[serde(default)]
    pub integrated: Option<bool>,
}

/// One NVMe controller's temperatures (°C).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Nvme {
    /// Controller name, e.g. `nvme0`.
    pub name: String,
    pub model: Option<String>,
    /// Composite temperature.
    pub composite_c: Option<f64>,
    /// Additional sensors, `(label, °C)`, e.g. `Sensor 1`.
    #[serde(default)]
    pub sensors: Vec<NvmeSensor>,
    /// `hwmon` or `smart-log`.
    pub source: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct NvmeSensor {
    pub label: String,
    pub temp_c: f64,
}

/// One NPU. Only fields the driver exposes are filled; the rest stay `None`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Npu {
    pub idx: u32,
    /// Kernel driver: `intel_vpu` or `amdxdna`.
    pub driver: String,
    pub name: String,
    /// Runtime power state of the device (`active`, `suspended`, ...).
    pub state: Option<String>,
    /// Busy time over the last interval (`intel_vpu`: delta of `npu_busy_time_us`).
    pub busy_pct: Option<f64>,
    pub mhz: Option<f64>,
    pub max_mhz: Option<f64>,
    pub power_w: Option<f64>,
    /// NPU memory in use (`intel_vpu`: `npu_memory_utilization`).
    pub mem_used_mb: Option<f64>,
    /// Firmware version string (`amdxdna`).
    pub fw_version: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Battery {
    pub pct: Option<f64>,
    /// Positive while charging, negative while discharging.
    pub watts: Option<f64>,
    pub status: Option<String>,
    pub ac_online: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Fan {
    pub name: String,
    pub rpm: u32,
}

impl Snapshot {
    pub fn fs(&self, role: &str) -> Option<&Filesystem> {
        self.disk.filesystems.iter().find(|f| f.role == role)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_json_from_an_older_daemon_still_parses() {
        // current.json written before nvme/npu/pkg_src/vendor existed
        let old = r#"{"ts":1,"host":"h","cpu":{"model":null,"temp_c":50.0,"temp2_c":null,"temp3_c":null,"util_pct":3.0,
            "mhz":1.0,"load1":null,"load5":null,"load15":null,"threads":4,"pkg_w":null,"platform_w":null},
            "mem":{"total_mb":null,"avail_mb":null,"used_pct":null,"swap_total_mb":null,"swap_used_mb":null,
            "majflt_s":null,"swpin_s":null,"swpout_s":null},"disk":{"read_mbs":null,"write_mbs":null,"busy_pct":null,"filesystems":[]},
            "net":{"rx_mbs":null,"tx_mbs":null},"gpus":[{"idx":0,"name":"G","temp_c":1.0,"power_w":null,"power_limit_w":null,
            "util_pct":null,"vram_used_mb":null,"vram_total_mb":null,"sm_mhz":null,"mem_mhz":null,"fan_pct":null,"pstate":null,
            "clk_event_reasons":null}],"gpu_total_w":null,"est_total_w":null,"battery":null,"fans":[],"top_proc":null,
            "uptime_s":null,"flags":[]}"#;
        let s: Snapshot = serde_json::from_str(old).unwrap();
        assert!(s.nvme.is_empty() && s.npus.is_empty() && s.nvme_temp_c.is_none());
        assert_eq!(s.cpu.pkg_src, None);
        assert_eq!(s.gpus[0].vendor, None);
    }
}
