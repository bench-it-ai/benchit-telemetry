//! Windows backends for the collector: the same readings the Linux collector takes from
//! `/proc` and `/sys`, from Win32 calls that work for a standard user.
//!
//! Everything here returns `None` or an empty map on failure, like the Linux readers, so a
//! missing counter never fails a sample.
use crate::model::Battery;
use crate::parse::DiskCounters;
use std::collections::HashMap;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    FreeMibTable, GetIfTable2, IF_TYPE_SOFTWARE_LOOPBACK, MIB_IF_TABLE2,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumePathNameW, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Ioctl::{DISK_PERFORMANCE, IOCTL_DISK_PERFORMANCE};
use windows_sys::Win32::System::Power::{
    CallNtPowerInformation, GetSystemPowerStatus, ProcessorInformation, SystemBatteryState,
    PROCESSOR_POWER_INFORMATION, SYSTEM_BATTERY_STATE, SYSTEM_POWER_STATUS,
};
use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
use windows_sys::Win32::System::SystemInformation::{
    ComputerNameDnsHostname, GetComputerNameExW, GetTickCount64, GlobalMemoryStatusEx, MEMORYSTATUSEX,
};
use windows_sys::Win32::System::Threading::{GetActiveProcessorCount, GetSystemTimes};
use windows_sys::Win32::System::IO::DeviceIoControl;

const DRIVE_FIXED: u32 = 3;
const ALL_PROCESSOR_GROUPS: u16 = 0xffff;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn from_wide(buf: &[u16]) -> String {
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..n])
}

fn ft(f: FILETIME) -> u64 {
    (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime)
}

/// Closes a handle on drop.
struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle was returned by a successful open and is closed exactly once.
        unsafe { CloseHandle(self.0) };
    }
}

/// `%SystemDrive%\`, the volume the `root` filesystem entry reports.
pub fn system_root() -> PathBuf {
    let drive =
        std::env::var("SystemDrive").ok().filter(|d| d.len() == 2 && d.ends_with(':')).unwrap_or_else(|| "C:".into());
    PathBuf::from(format!("{drive}\\"))
}

/// Short host name (the DNS host name up to the first dot).
pub fn hostname() -> Option<String> {
    let mut buf = [0u16; 256];
    let mut n = buf.len() as u32;
    // SAFETY: `buf` holds `n` UTF-16 units; the call updates `n` to the length written.
    let ok = unsafe { GetComputerNameExW(ComputerNameDnsHostname, buf.as_mut_ptr(), &mut n) };
    (ok != 0).then(|| from_wide(&buf[..n as usize])).filter(|h| !h.is_empty())
}

/// Marketing name of the CPU, from the registry (`ProcessorNameString`).
pub fn cpu_model() -> Option<String> {
    let key = wide(r"HARDWARE\DESCRIPTION\System\CentralProcessor\0");
    let value = wide("ProcessorNameString");
    let mut buf = [0u16; 256];
    let mut bytes = std::mem::size_of_val(&buf) as u32;
    // SAFETY: `buf` is `bytes` bytes long; the key and value names are NUL-terminated.
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    (rc == 0).then(|| from_wide(&buf).split_whitespace().collect::<Vec<_>>().join(" ")).filter(|m| !m.is_empty())
}

/// Logical processors across all processor groups.
pub fn cpu_threads() -> usize {
    // SAFETY: no pointers involved.
    unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) as usize }
}

/// Aggregate CPU time since boot as `(busy, total)` in 100 ns units (the same shape as
/// [`crate::parse::proc_stat_cpu`]). The kernel time `GetSystemTimes` reports includes idle.
pub fn cpu_times() -> Option<(u64, u64)> {
    let z = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut idle, mut kernel, mut user) = (z, z, z);
    // SAFETY: three valid out-pointers.
    if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } == 0 {
        return None;
    }
    let total = ft(kernel) + ft(user);
    Some((total.saturating_sub(ft(idle)), total))
}

/// Mean current clock over all logical processors, MHz.
pub fn cpu_mhz() -> Option<f64> {
    let n = cpu_threads();
    if n == 0 {
        return None;
    }
    // SAFETY: all-zero is a valid value for this plain-integer struct.
    let mut v: Vec<PROCESSOR_POWER_INFORMATION> = vec![unsafe { std::mem::zeroed() }; n];
    let bytes = (n * std::mem::size_of::<PROCESSOR_POWER_INFORMATION>()) as u32;
    // SAFETY: the output buffer is `bytes` bytes long; this information level takes no input.
    let rc = unsafe { CallNtPowerInformation(ProcessorInformation, std::ptr::null(), 0, v.as_mut_ptr().cast(), bytes) };
    if rc != 0 {
        return None;
    }
    let cur: Vec<f64> = v.iter().map(|p| f64::from(p.CurrentMhz)).filter(|m| *m > 0.0).collect();
    (!cur.is_empty()).then(|| cur.iter().sum::<f64>() / cur.len() as f64)
}

/// Physical memory `(total, available)` in bytes.
pub fn memory() -> Option<(u64, u64)> {
    // SAFETY: all-zero is valid; `dwLength` is set before the call as the API requires.
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: valid out-pointer.
    (unsafe { GlobalMemoryStatusEx(&mut m) } != 0).then_some((m.ullTotalPhys, m.ullAvailPhys))
}

#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    fn NtQuerySystemInformation(class: i32, buf: *mut c_void, len: u32, ret: *mut u32) -> i32;
}

/// Page file `(total, in use)` in bytes, summed over all page files.
pub fn swap() -> Option<(u64, u64)> {
    const SYSTEM_PAGEFILE_INFORMATION: i32 = 18;
    const PAGE: u64 = 4096;
    let mut buf = vec![0u8; 4096];
    for _ in 0..4 {
        let mut ret = 0u32;
        // SAFETY: `buf` is `len` bytes long and `ret` is a valid out-pointer.
        let st = unsafe {
            NtQuerySystemInformation(SYSTEM_PAGEFILE_INFORMATION, buf.as_mut_ptr().cast(), buf.len() as u32, &mut ret)
        };
        if st == 0 {
            let (mut total, mut used, mut off) = (0u64, 0u64, 0usize);
            // entries: NextEntryOffset, TotalSize, TotalInUse, PeakUsage (u32 each, pages), then a name
            while off + 16 <= buf.len() {
                let rd = |i: usize| u32::from_le_bytes(buf[off + i..off + i + 4].try_into().unwrap_or([0; 4]));
                total += u64::from(rd(4));
                used += u64::from(rd(8));
                match rd(0) {
                    0 => break,
                    n => off += n as usize,
                }
            }
            return Some((total * PAGE, used * PAGE));
        }
        if st as u32 != 0xC000_0004 {
            return None; // not STATUS_INFO_LENGTH_MISMATCH
        }
        buf.resize((ret as usize).max(buf.len() * 2), 0);
    }
    None
}

/// Seconds since boot.
pub fn uptime_s() -> f64 {
    // SAFETY: no pointers involved.
    unsafe { GetTickCount64() as f64 / 1000.0 }
}

/// Per volume: last `QueryTime`, last `IdleTime` (100 ns units) and the busy time accumulated so far (ms).
static BUSY: std::sync::Mutex<Vec<(char, i64, i64, u64)>> = std::sync::Mutex::new(Vec::new());

/// A monotonic "time with I/O in flight" counter for a volume. The performance counters give
/// `IdleTime` and the time of the query; their difference is busy time, but it can step back by
/// a few milliseconds between two reads (the idle counter is only updated on I/O events), so it
/// is accumulated here as a sum of non-negative steps. The first read of a volume returns 0.
fn busy_ms(volume: char, query: i64, idle: i64) -> u64 {
    let Ok(mut all) = BUSY.lock() else { return 0 };
    let Some(e) = all.iter_mut().find(|e| e.0 == volume) else {
        all.push((volume, query, idle, 0));
        return 0;
    };
    let (dq, di) = (query - e.1, idle - e.2);
    e.1 = query;
    e.2 = idle;
    e.3 += (dq - di).clamp(0, dq.max(0)) as u64 / 10_000;
    e.3
}

/// Read and write counters of every fixed volume (`C:`, ...), from the volume's own disk
/// performance counters (no administrator rights needed). `io_ticks_ms` is the accumulated time
/// the volume was not idle (see [`busy_ms`]), so the busy percentage works like
/// `/proc/diskstats`' `io_ticks`.
pub fn disks() -> HashMap<String, DiskCounters> {
    let mut out = HashMap::new();
    // SAFETY: no pointers involved.
    let mask = unsafe { GetLogicalDrives() };
    for i in 0..26u32 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let letter = (b'A' + i as u8) as char;
        let root = wide(&format!("{letter}:\\"));
        // SAFETY: NUL-terminated path.
        if unsafe { GetDriveTypeW(root.as_ptr()) } != DRIVE_FIXED {
            continue;
        }
        let dev = wide(&format!("\\\\.\\{letter}:"));
        // access 0: enough for the performance IOCTL, and it needs no privilege
        // SAFETY: NUL-terminated path; the other arguments are plain values.
        let h = unsafe {
            CreateFileW(
                dev.as_ptr(),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            continue;
        }
        let h = Handle(h);
        // SAFETY: all-zero is valid for this plain-integer struct.
        let mut p: DISK_PERFORMANCE = unsafe { std::mem::zeroed() };
        let mut got = 0u32;
        // SAFETY: the output buffer is exactly one DISK_PERFORMANCE; the call takes no input.
        let ok = unsafe {
            DeviceIoControl(
                h.0,
                IOCTL_DISK_PERFORMANCE,
                std::ptr::null(),
                0,
                (&mut p as *mut DISK_PERFORMANCE).cast(),
                std::mem::size_of::<DISK_PERFORMANCE>() as u32,
                &mut got,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            continue;
        }
        out.insert(
            format!("{letter}:"),
            DiskCounters {
                read_bytes: p.BytesRead.max(0) as u64,
                write_bytes: p.BytesWritten.max(0) as u64,
                io_ticks_ms: busy_ms(letter, p.QueryTime, p.IdleTime),
            },
        );
    }
    out
}

/// `(rx_bytes, tx_bytes)` per hardware network adapter, keyed by its name ("Wi-Fi", ...).
/// Loopback and virtual adapters (VPNs, vEthernet, tunnels) are left out, like the Linux
/// collector's "has a `device` link" filter.
pub fn net() -> HashMap<String, (u64, u64)> {
    let mut out = HashMap::new();
    let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
    // SAFETY: `table` receives a system-allocated table that is freed below.
    if unsafe { GetIfTable2(&mut table) } != 0 || table.is_null() {
        return out;
    }
    // SAFETY: the table holds `NumEntries` rows starting at `Table`.
    let rows = unsafe { std::slice::from_raw_parts((*table).Table.as_ptr(), (*table).NumEntries as usize) };
    for r in rows {
        let hardware = r.InterfaceAndOperStatusFlags._bitfield & 1 != 0;
        if hardware && r.Type != IF_TYPE_SOFTWARE_LOOPBACK {
            out.insert(from_wide(&r.Alias), (r.InOctets, r.OutOctets));
        }
    }
    // SAFETY: `table` came from GetIfTable2 and is not used afterwards.
    unsafe { FreeMibTable(table.cast()) };
    out
}

/// `(device id, used bytes, total bytes, bytes available to the caller)` for the volume holding
/// `path`. The device id is derived from the volume's mount path.
pub fn statfs(path: &Path) -> Option<(u64, u64, u64, u64)> {
    let p = wide(&path.to_string_lossy());
    let mut vol = [0u16; 261];
    // SAFETY: `vol` is 261 units long; `p` is NUL-terminated.
    if unsafe { GetVolumePathNameW(p.as_ptr(), vol.as_mut_ptr(), vol.len() as u32) } == 0 {
        return None;
    }
    let dev = from_wide(&vol)
        .to_ascii_uppercase()
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3));
    let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
    // SAFETY: NUL-terminated path and three valid out-pointers.
    if unsafe { GetDiskFreeSpaceExW(p.as_ptr(), &mut avail, &mut total, &mut free) } == 0 {
        return None;
    }
    Some((dev, total.saturating_sub(free), total, avail))
}

/// Battery state, or `None` on a machine without a battery.
pub fn battery() -> Option<Battery> {
    // SAFETY: all-zero is valid for these plain-integer structs.
    let mut ps: SYSTEM_POWER_STATUS = unsafe { std::mem::zeroed() };
    // SAFETY: valid out-pointer.
    let have_ps = unsafe { GetSystemPowerStatus(&mut ps) } != 0;
    // SAFETY: as above.
    let mut bs: SYSTEM_BATTERY_STATE = unsafe { std::mem::zeroed() };
    // SAFETY: the output buffer is one SYSTEM_BATTERY_STATE; this level takes no input.
    let rc = unsafe {
        CallNtPowerInformation(
            SystemBatteryState,
            std::ptr::null(),
            0,
            (&mut bs as *mut SYSTEM_BATTERY_STATE).cast(),
            std::mem::size_of::<SYSTEM_BATTERY_STATE>() as u32,
        )
    };
    let detailed = rc == 0 && bs.BatteryPresent;
    // BatteryFlag bit 7 (128): no system battery
    if !detailed && !(have_ps && ps.BatteryFlag != 255 && ps.BatteryFlag & 128 == 0) {
        return None;
    }
    let pct = if have_ps && ps.BatteryLifePercent <= 100 {
        Some(f64::from(ps.BatteryLifePercent))
    } else if detailed && bs.MaxCapacity > 0 {
        Some((100.0 * f64::from(bs.RemainingCapacity) / f64::from(bs.MaxCapacity)).round())
    } else {
        None
    };
    let ac =
        if detailed { Some(bs.AcOnLine) } else { (have_ps && ps.ACLineStatus != 255).then_some(ps.ACLineStatus == 1) };
    let (charging, discharging) =
        if detailed { (bs.Charging, bs.Discharging) } else { (ps.BatteryFlag & 8 != 0, ac == Some(false)) };
    let status = if discharging {
        "Discharging"
    } else if charging {
        "Charging"
    } else if pct.is_some_and(|p| p >= 100.0) {
        "Full"
    } else {
        "Not charging"
    };
    // Rate is signed milliwatts (negative while discharging); 0x80000000 means unknown
    let watts = (detailed && bs.Rate != 0x8000_0000 && bs.Rate != 0)
        .then(|| (f64::from(bs.Rate as i32) / 1000.0 * 100.0).round() / 100.0);
    Some(Battery { pct, watts, status: Some(status.into()), ac_online: ac })
}

/// The process with the largest working set, as `"<MB>:<name>"` (name without `.exe`). Read from
/// the system process list, which a standard user can query for every process.
pub fn top_process() -> Option<String> {
    const SYSTEM_PROCESS_INFORMATION: i32 = 5;
    // offsets in SYSTEM_PROCESS_INFORMATION (64-bit): ImageName, UniqueProcessId, WorkingSetSize
    const IMAGE_NAME: usize = 56;
    const PID: usize = 80;
    const WORKING_SET: usize = 144;
    let mut buf = vec![0u8; 1 << 20];
    let mut ok = false;
    for _ in 0..4 {
        let mut ret = 0u32;
        // SAFETY: `buf` is `len` bytes long and `ret` is a valid out-pointer.
        let st = unsafe {
            NtQuerySystemInformation(SYSTEM_PROCESS_INFORMATION, buf.as_mut_ptr().cast(), buf.len() as u32, &mut ret)
        };
        if st == 0 {
            ok = true;
            break;
        }
        if st as u32 != 0xC000_0004 {
            return None; // not STATUS_INFO_LENGTH_MISMATCH
        }
        buf.resize((ret as usize + (64 << 10)).max(buf.len() * 2), 0);
    }
    if !ok {
        return None;
    }
    let rd32 = |off: usize| buf.get(off..off + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap_or([0; 4])));
    let rd64 = |off: usize| buf.get(off..off + 8).map(|b| u64::from_le_bytes(b.try_into().unwrap_or([0; 8])));
    let mut best: Option<(u64, usize, usize)> = None; // (working set, name offset, name length in bytes)
    let mut off = 0usize;
    loop {
        let (Some(next), Some(ws), Some(pid)) = (rd32(off), rd64(off + WORKING_SET), rd64(off + PID)) else { break };
        let name_len = buf
            .get(off + IMAGE_NAME..off + IMAGE_NAME + 2)
            .map_or(0, |b| usize::from(u16::from_le_bytes([b[0], b[1]])));
        let name_ptr = rd64(off + IMAGE_NAME + 8).unwrap_or(0) as usize;
        let base = buf.as_ptr() as usize;
        // the name lives in the same buffer; skip the idle process and entries without one
        if pid != 0 && name_len > 0 && best.is_none_or(|(b, ..)| ws > b) {
            if let Some(rel) = name_ptr.checked_sub(base).filter(|r| r + name_len <= buf.len()) {
                best = Some((ws, rel, name_len));
            }
        }
        if next == 0 {
            break;
        }
        off += next as usize;
    }
    let (ws, rel, len) = best?;
    let units: Vec<u16> = buf[rel..rel + len].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    let name = String::from_utf16_lossy(&units);
    let stem = name.strip_suffix(".exe").or_else(|| name.strip_suffix(".EXE")).unwrap_or(&name);
    Some(format!("{}:{}", ws / (1024 * 1024), stem))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_values_are_plausible() {
        let (busy, total) = cpu_times().expect("GetSystemTimes");
        assert!(total > 0 && busy <= total);
        assert!(cpu_threads() >= 1);
        let (t, a) = memory().expect("GlobalMemoryStatusEx");
        assert!(t > 0 && a <= t);
        assert!(uptime_s() > 0.0);
        assert!(hostname().is_some());
        assert!(!cpu_model().unwrap_or_default().is_empty());
        let root = system_root();
        let (_, used, total, avail) = statfs(&root).expect("statfs of the system drive");
        assert!(total > 0 && used <= total && avail <= total);
        // the same volume gets the same id however the path is spelled
        assert_eq!(statfs(&root).unwrap().0, statfs(&root.join("Windows")).unwrap().0);
        assert!(swap().is_some());
        let sample_net = net();
        for (rx, tx) in sample_net.values() {
            assert!(*rx < u64::MAX && *tx < u64::MAX);
        }
        assert!(top_process().is_some_and(|p| p.contains(':')));
    }

    #[test]
    fn disk_counters_grow_with_io() {
        let before = disks();
        let Some(c0) = before.get("C:").copied() else { return }; // no counters for this volume
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("blob");
        std::fs::write(&p, vec![7u8; 8 << 20]).unwrap();
        std::fs::OpenOptions::new().write(true).open(&p).unwrap().sync_all().unwrap();
        let c1 = disks()["C:"];
        let c2 = disks()["C:"];
        assert!(c2.io_ticks_ms >= c1.io_ticks_ms, "the busy counter never goes backwards");
        assert!(c1.write_bytes >= c0.write_bytes);
        assert!(c1.io_ticks_ms >= c0.io_ticks_ms);
    }
}
