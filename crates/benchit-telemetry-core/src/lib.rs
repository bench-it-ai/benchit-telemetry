//! # benchit-telemetry-core
//!
//! Linux and Windows workstation telemetry for benchmarking: CPU (utilization, clocks,
//! temperatures, RAPL package/platform power), memory and swap pressure, disk and network
//! throughput, filesystem usage, fans, battery, and NVIDIA GPUs (via `nvidia-smi`).
//!
//! * [`collect::Collector`] takes rate-aware [`model::Snapshot`]s from `/proc`, `/sys` and
//!   `nvidia-smi` (on Windows, from Win32 calls in the `winsys` module).
//! * [`store::Store`] persists snapshots to a SQLite database with a fixed retention window
//!   (30 days by default) and answers history, summary and benchmark-mark queries.
//! * [`panel`] renders snapshots for desktop panels (text, conky, legacy JSON feed).

#![recursion_limit = "256"]

pub mod amdgpu;
pub mod collect;
pub mod cpupower;
pub mod energy;
pub mod gpu;
pub mod model;
pub mod npu;
pub mod nvme;
pub mod panel;
pub mod parse;
pub mod paths;
pub mod prefs;
pub mod store;
pub(crate) mod sysfs;
pub mod timefmt;
#[cfg(windows)]
pub mod winsys;

pub use collect::{Collector, CollectorConfig};
pub use model::Snapshot;
pub use prefs::{ExportKind, ExportRange, PanelPrefs, TempUnit};
pub use store::Store;
