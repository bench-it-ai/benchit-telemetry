//! SQLite history store with a rolling retention window.
//!
//! The schema (version 1) is documented in the README. Tables: `samples` (one row per
//! sample), `gpu_samples` (one row per GPU per sample), `marks` (named benchmark windows),
//! `meta`, and the convenience view `samples_wide`.
use crate::energy;
use crate::model::Snapshot;
use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use serde_json::{Map, Value};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Current schema version, stored in `PRAGMA user_version`.
/// v1: initial. v2: `marks(name, id)` index and a four-GPU `samples_wide` view.
/// v3: `nvme_samples` and `npu_samples` tables; new nullable columns `samples.cpu_pkg_src`,
/// `nvme_temp_c`, `npu_busy_pct`, `npu_mhz` and `gpu_samples.vendor`, `integrated`.
pub const SCHEMA_VERSION: i64 = 3;

/// A caller mistake (bad time expression, unknown field, ...): reported as HTTP 400.
#[derive(Debug)]
pub struct BadRequest(pub String);
impl std::fmt::Display for BadRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for BadRequest {}

/// The database is missing or not readable yet: reported as HTTP 503.
#[derive(Debug)]
pub struct Unavailable(pub String);
impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Unavailable {}

fn bad(msg: impl Into<String>) -> anyhow::Error {
    BadRequest(msg.into()).into()
}

const TABLES: &str = r#"
CREATE TABLE IF NOT EXISTS samples(
  ts INTEGER NOT NULL, host TEXT NOT NULL,
  cpu_temp_c REAL, cpu_temp2_c REAL, cpu_temp3_c REAL, cpu_util_pct REAL, cpu_mhz REAL, load1 REAL,
  cpu_pkg_w REAL, platform_w REAL, gpu_total_w REAL, est_total_w REAL,
  mem_total_mb REAL, mem_avail_mb REAL, mem_used_pct REAL, swap_used_mb REAL,
  majflt_s REAL, swpin_s REAL, swpout_s REAL,
  root_used_gb REAL, root_total_gb REAL, root_used_pct REAL,
  home_used_gb REAL, home_total_gb REAL, home_used_pct REAL,
  disk_read_mbs REAL, disk_write_mbs REAL, disk_busy_pct REAL,
  net_rx_mbs REAL, net_tx_mbs REAL,
  bat_pct REAL, bat_w REAL, ac_online INTEGER,
  fans_json TEXT, top_proc TEXT, flags TEXT, uptime_s REAL,
  PRIMARY KEY(host, ts));
CREATE TABLE IF NOT EXISTS gpu_samples(
  ts INTEGER NOT NULL, host TEXT NOT NULL, idx INTEGER NOT NULL, name TEXT,
  temp_c REAL, power_w REAL, power_limit_w REAL, util_pct REAL,
  vram_used_mb REAL, vram_total_mb REAL, sm_mhz REAL, mem_mhz REAL, fan_pct REAL,
  pstate TEXT, clk_event_reasons TEXT,
  PRIMARY KEY(host, ts, idx));
CREATE TABLE IF NOT EXISTS marks(
  id INTEGER PRIMARY KEY AUTOINCREMENT, host TEXT, name TEXT NOT NULL,
  t_start REAL NOT NULL, t_end REAL, cmd TEXT, exit_code INTEGER, note TEXT);
CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT);
CREATE INDEX IF NOT EXISTS samples_ts ON samples(ts);
CREATE INDEX IF NOT EXISTS gpu_samples_ts ON gpu_samples(ts);
CREATE INDEX IF NOT EXISTS marks_name ON marks(name, id);
"#;

const V3_TABLES: &str = r#"
CREATE TABLE IF NOT EXISTS nvme_samples(
  ts INTEGER NOT NULL, host TEXT NOT NULL, idx INTEGER NOT NULL, name TEXT, model TEXT,
  composite_c REAL, sensors_json TEXT, source TEXT,
  PRIMARY KEY(host, ts, idx));
CREATE TABLE IF NOT EXISTS npu_samples(
  ts INTEGER NOT NULL, host TEXT NOT NULL, idx INTEGER NOT NULL, driver TEXT, name TEXT, state TEXT,
  busy_pct REAL, mhz REAL, max_mhz REAL, power_w REAL, mem_used_mb REAL, fw_version TEXT,
  PRIMARY KEY(host, ts, idx));
CREATE INDEX IF NOT EXISTS nvme_samples_ts ON nvme_samples(ts);
CREATE INDEX IF NOT EXISTS npu_samples_ts ON npu_samples(ts);
"#;

/// Columns added after v2, always at the end and nullable, so `ALTER TABLE ... ADD COLUMN` can
/// add them to an existing table and old rows read NULL. They are appended to the pristine
/// `samples` / `gpu_samples` definitions here instead of editing [`TABLES`], which keeps that
/// script identical to what v1 and v2 databases were created with.
const V3_COLUMNS: &[(&str, &str, &str)] = &[
    ("samples", "cpu_pkg_src", "TEXT"),
    ("samples", "nvme_temp_c", "REAL"),
    ("samples", "npu_busy_pct", "REAL"),
    ("samples", "npu_mhz", "REAL"),
    ("gpu_samples", "vendor", "TEXT"),
    ("gpu_samples", "integrated", "INTEGER"),
];

/// Column names, in order, written by [`Store::insert`]. Inserts name their columns so the
/// physical column order of an old or partially migrated database does not matter.
const SAMPLE_COLS: &str = "ts,host,cpu_temp_c,cpu_temp2_c,cpu_temp3_c,cpu_util_pct,cpu_mhz,load1,cpu_pkg_w,platform_w,\
    gpu_total_w,est_total_w,mem_total_mb,mem_avail_mb,mem_used_pct,swap_used_mb,majflt_s,swpin_s,swpout_s,\
    root_used_gb,root_total_gb,root_used_pct,home_used_gb,home_total_gb,home_used_pct,\
    disk_read_mbs,disk_write_mbs,disk_busy_pct,net_rx_mbs,net_tx_mbs,bat_pct,bat_w,ac_online,\
    fans_json,top_proc,flags,uptime_s,cpu_pkg_src,nvme_temp_c,npu_busy_pct,npu_mhz";
const GPU_COLS: &str =
    "ts,host,idx,name,temp_c,power_w,power_limit_w,util_pct,vram_used_mb,vram_total_mb,sm_mhz,mem_mhz,\
    fan_pct,pstate,clk_event_reasons,vendor,integrated";
const NVME_COLS: &str = "ts,host,idx,name,model,composite_c,sensors_json,source";
const NPU_COLS: &str = "ts,host,idx,driver,name,state,busy_pct,mhz,max_mhz,power_w,mem_used_mb,fw_version";

/// `(table, column, declared type)` of every column the current schema expects, read from a
/// pristine in-memory database so the table definitions stay the single source of truth.
fn expected_columns() -> &'static Vec<(String, String, String)> {
    static COLS: std::sync::OnceLock<Vec<(String, String, String)>> = std::sync::OnceLock::new();
    COLS.get_or_init(|| {
        let conn = Connection::open_in_memory().expect("in-memory sqlite");
        conn.execute_batch(TABLES).expect("TABLES");
        for (t, c, ty) in V3_COLUMNS {
            conn.execute(&format!("ALTER TABLE {t} ADD COLUMN {c} {ty}"), []).expect("V3_COLUMNS");
        }
        conn.execute_batch(V3_TABLES).expect("V3_TABLES");
        let mut out = Vec::new();
        for t in ["samples", "gpu_samples", "nvme_samples", "npu_samples", "marks", "meta"] {
            let mut st = conn.prepare(&format!("PRAGMA table_info({t})")).expect("table_info");
            let rows = st
                .query_map([], |r| Ok((t.to_string(), r.get::<_, String>(1)?, r.get::<_, String>(2)?)))
                .expect("table_info rows");
            out.extend(rows.map(|r| r.expect("row")));
        }
        out
    })
}

fn table_columns(conn: &Connection, table: &str) -> Result<Vec<String>> {
    Ok(conn
        .prepare(&format!("PRAGMA table_info({table})"))?
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Add every expected column a table lacks (`ALTER TABLE ... ADD COLUMN`). Returns how many.
fn heal_columns(conn: &Connection) -> Result<usize> {
    let mut added = 0;
    let mut cache: std::collections::HashMap<String, Vec<String>> = Default::default();
    for (table, col, ty) in expected_columns() {
        if !cache.contains_key(table) {
            cache.insert(table.clone(), table_columns(conn, table)?);
        }
        if !cache[table].iter().any(|c| c == col) {
            conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {col} {ty}"), [])
                .with_context(|| format!("adding column {table}.{col}"))?;
            added += 1;
        }
    }
    Ok(added)
}

/// True when the database already has the current schema: version markers, every table and
/// column, the indexes and a `samples_wide` view that covers every `samples` column. Read-only.
fn schema_is_current(conn: &Connection) -> Result<bool> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version != SCHEMA_VERSION {
        return Ok(false);
    }
    let names = |kind: &str| -> Result<Vec<String>> {
        Ok(conn
            .prepare("SELECT name FROM sqlite_master WHERE type=?1")?
            .query_map([kind], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    };
    let (tables, indexes, views) = (names("table")?, names("index")?, names("view")?);
    let want_tables = ["samples", "gpu_samples", "marks", "meta", "nvme_samples", "npu_samples"];
    let want_indexes = ["samples_ts", "gpu_samples_ts", "marks_name", "nvme_samples_ts", "npu_samples_ts"];
    if !want_tables.iter().all(|t| tables.iter().any(|x| x == t))
        || !want_indexes.iter().all(|i| indexes.iter().any(|x| x == i))
        || !views.iter().any(|v| v == "samples_wide")
    {
        return Ok(false);
    }
    let mut have: std::collections::HashMap<&str, Vec<String>> = Default::default();
    for t in want_tables {
        have.insert(t, table_columns(conn, t)?);
    }
    if !expected_columns().iter().all(|(t, c, _)| have[t.as_str()].iter().any(|x| x == c)) {
        return Ok(false);
    }
    let wide = table_columns(conn, "samples_wide")?;
    if !have["samples"].iter().all(|c| wide.contains(c)) {
        return Ok(false);
    }
    let meta: Option<String> =
        conn.query_row("SELECT value FROM meta WHERE key='schema_version'", [], |r| r.get(0)).optional()?;
    Ok(meta.as_deref() == Some(&SCHEMA_VERSION.to_string()))
}

/// Number of GPUs exposed as `gpuN_*` columns in `samples_wide`.
pub const WIDE_GPUS: usize = 4;

fn wide_view_sql() -> String {
    let mut cols = String::new();
    let mut joins = String::new();
    for i in 0..WIDE_GPUS {
        cols.push_str(&format!(
            ",\n  g{i}.temp_c AS gpu{i}_temp_c, g{i}.power_w AS gpu{i}_power_w, g{i}.util_pct AS gpu{i}_util_pct, \
             g{i}.vram_used_mb AS gpu{i}_vram_used_mb, g{i}.sm_mhz AS gpu{i}_sm_mhz"
        ));
        joins.push_str(&format!("\nLEFT JOIN gpu_samples g{i} ON g{i}.host=s.host AND g{i}.ts=s.ts AND g{i}.idx={i}"));
    }
    format!(
        "DROP VIEW IF EXISTS samples_wide;\nCREATE VIEW samples_wide AS\n\
         SELECT datetime(s.ts,'unixepoch','localtime') AS local_time, s.*{cols}\nFROM samples s{joins};"
    )
}

/// Create or repair the schema. Safe to run on any database, whatever its `user_version`:
/// a quick read-only check returns early when everything is already there. Otherwise one
/// transaction creates missing tables and indexes, adds every missing column, rebuilds the
/// `samples_wide` view and only then writes `meta.schema_version` and `user_version`. This heals
/// a database an earlier partial v3 build marked as v3 without finishing the migration.
fn init_schema(conn: &Connection) -> Result<()> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version > SCHEMA_VERSION {
        bail!(
            "database schema v{version} was written by a newer benchit-telemetry (this build understands up to v{SCHEMA_VERSION}); \
             refusing to touch it"
        );
    }
    if schema_is_current(conn)? {
        return Ok(());
    }
    // 0 = fresh database, or a v1 database from before user_version was used; 1 and 2 = older
    // builds; 3 = current, possibly left incomplete by a partial build.
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(TABLES)?;
    tx.execute_batch(V3_TABLES)?;
    heal_columns(&tx)?;
    tx.execute_batch(&wide_view_sql())?;
    tx.execute("INSERT OR REPLACE INTO meta VALUES('schema_version', ?1)", params![SCHEMA_VERSION.to_string()])?;
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    tx.commit()?;
    Ok(())
}

/// Numeric `samples` columns that may be requested through history/summary queries.
pub const SAMPLE_FIELDS: &[&str] = &[
    "cpu_temp_c",
    "cpu_temp2_c",
    "cpu_temp3_c",
    "cpu_util_pct",
    "cpu_mhz",
    "load1",
    "cpu_pkg_w",
    "platform_w",
    "gpu_total_w",
    "est_total_w",
    "mem_total_mb",
    "mem_avail_mb",
    "mem_used_pct",
    "swap_used_mb",
    "majflt_s",
    "swpin_s",
    "swpout_s",
    "root_used_gb",
    "root_total_gb",
    "root_used_pct",
    "home_used_gb",
    "home_total_gb",
    "home_used_pct",
    "disk_read_mbs",
    "disk_write_mbs",
    "disk_busy_pct",
    "net_rx_mbs",
    "net_tx_mbs",
    "bat_pct",
    "bat_w",
    "ac_online",
    "uptime_s",
    "nvme_temp_c",
    "npu_busy_pct",
    "npu_mhz",
];
/// Text `samples` columns (returned as-is, never averaged).
pub const SAMPLE_TEXT_FIELDS: &[&str] = &["host", "fans_json", "top_proc", "flags", "cpu_pkg_src"];
/// Numeric `gpu_samples` columns.
pub const GPU_FIELDS: &[&str] = &[
    "temp_c",
    "power_w",
    "power_limit_w",
    "util_pct",
    "vram_used_mb",
    "vram_total_mb",
    "sm_mhz",
    "mem_mhz",
    "fan_pct",
];
/// Metrics included in [`Store::summary`] by default.
pub const SUMMARY_FIELDS: &[&str] = &[
    "cpu_temp_c",
    "cpu_util_pct",
    "cpu_mhz",
    "cpu_pkg_w",
    "platform_w",
    "gpu_total_w",
    "est_total_w",
    "mem_used_pct",
    "swap_used_mb",
    "disk_read_mbs",
    "disk_write_mbs",
    "disk_busy_pct",
    "net_rx_mbs",
    "net_tx_mbs",
    "nvme_temp_c",
];

/// Numeric `nvme_samples` columns.
pub const NVME_FIELDS: &[&str] = &["composite_c"];
/// Numeric `npu_samples` columns.
pub const NPU_FIELDS: &[&str] = &["busy_pct", "mhz", "max_mhz", "power_w", "mem_used_mb"];

/// Per-device tables, for [`Store::device_count`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceTable {
    Gpu,
    Nvme,
    Npu,
}

impl DeviceTable {
    fn table(self) -> &'static str {
        match self {
            DeviceTable::Gpu => "gpu_samples",
            DeviceTable::Nvme => "nvme_samples",
            DeviceTable::Npu => "npu_samples",
        }
    }
}

/// A bare read-write SQLite connection (test helper; bypasses schema checks).
#[doc(hidden)]
pub fn raw_connection(path: &Path) -> Result<Connection> {
    Ok(Connection::open(path)?)
}

/// Write the exact database an earlier partial v3 build left behind (test helper): the v2
/// tables and index, only `samples.nvme_temp_c` added, no `cpu_pkg_src` or `npu_*` columns, no
/// `nvme_samples` / `npu_samples` tables, yet `user_version` and `meta.schema_version` say 3.
/// Holds one old row.
#[doc(hidden)]
pub fn write_partial_v3_fixture(path: &Path) -> Result<()> {
    let c = Connection::open(path)?;
    c.execute_batch(TABLES)?;
    c.execute("ALTER TABLE samples ADD COLUMN nvme_temp_c REAL", [])?;
    c.execute("INSERT INTO samples(ts,host,cpu_util_pct,nvme_temp_c) VALUES(1000,'h',42.0,40.0)", [])?;
    c.execute("INSERT INTO gpu_samples(ts,host,idx,name,power_w) VALUES(1000,'h',0,'G',100.0)", [])?;
    c.execute("INSERT OR REPLACE INTO meta VALUES('schema_version','3')", [])?;
    c.pragma_update(None, "user_version", 3)?;
    Ok(())
}

pub struct Store {
    conn: Connection,
    path: PathBuf,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Stats {
    pub field: String,
    pub n: usize,
    pub min: f64,
    pub avg: f64,
    pub p95: f64,
    pub max: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Summary {
    pub from: i64,
    pub to: i64,
    pub samples: usize,
    /// Estimated energy in Wh: trapezoid integral of `est_total_w` (GPU board power + CPU package
    /// power when readable). Gaps longer than 3 sample intervals are skipped, not interpolated.
    pub energy_est_wh: Option<f64>,
    /// Which sources fed `energy_est_wh`: `gpu` and/or `cpu_pkg`.
    pub energy_sources: Vec<String>,
    /// Seconds of the window covered by the energy integral.
    pub coverage_s: i64,
    /// Same integral over `platform_w` (whole-platform RAPL "psys"), where the machine has it.
    pub platform_energy_est_wh: Option<f64>,
    pub metrics: Vec<Stats>,
    /// Per-GPU statistics keyed by index.
    pub gpus: Vec<(u32, Vec<Stats>)>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Mark {
    pub id: i64,
    pub host: Option<String>,
    pub name: String,
    pub t_start: f64,
    pub t_end: Option<f64>,
    pub cmd: Option<String>,
    pub exit_code: Option<i64>,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub path: String,
    pub size_bytes: u64,
    pub samples: i64,
    pub gpu_samples: i64,
    pub first_ts: Option<i64>,
    pub last_ts: Option<i64>,
    pub schema_version: i64,
}

/// Validate a comma-separated field list against an allow-list.
pub fn validate_fields(requested: &str, allowed: &[&str]) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for f in requested.split(',').map(str::trim).filter(|f| !f.is_empty()) {
        if !allowed.contains(&f) {
            return Err(bad(format!("unknown field {f:?}; allowed: {}", allowed.join(","))));
        }
        out.push(f.to_string());
    }
    Ok(out)
}

/// Trapezoid integral (Wh) of a `(ts, watts)` series, skipping spans longer than `max_gap` seconds.
/// Returns `(energy, seconds covered)`; `None` when no span qualifies.
pub(crate) fn integrate(series: &[(i64, f64)], max_gap: i64) -> (Option<f64>, i64) {
    let (mut ws, mut cov) = (0.0, 0i64);
    for w in series.windows(2) {
        let dt = w[1].0 - w[0].0;
        if dt > 0 && dt <= max_gap {
            ws += dt as f64 * (w[0].1 + w[1].1) / 2.0;
            cov += dt;
        }
    }
    ((cov > 0).then_some(ws / 3600.0), cov)
}

fn stats(field: &str, mut v: Vec<f64>) -> Option<Stats> {
    v.retain(|x| x.is_finite());
    if v.is_empty() {
        return None;
    }
    let n = v.len();
    let (min, max) = v.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), &x| (lo.min(x), hi.max(x)));
    let avg = v.iter().sum::<f64>() / n as f64;
    // p95 by selection (linear time) instead of sorting the whole window
    let idx = ((0.95 * (n - 1) as f64).round() as usize).min(n - 1);
    let p95 = *v.select_nth_unstable_by(idx, |a, b| a.total_cmp(b)).1;
    Some(Stats { field: field.into(), n, min, avg, p95, max })
}

fn row_to_map(row: &rusqlite::Row, cols: &[String]) -> rusqlite::Result<Map<String, Value>> {
    let mut m = Map::new();
    for (i, c) in cols.iter().enumerate() {
        let v = match row.get_ref(i)? {
            rusqlite::types::ValueRef::Null => Value::Null,
            rusqlite::types::ValueRef::Integer(x) => Value::from(x),
            rusqlite::types::ValueRef::Real(x) => {
                serde_json::Number::from_f64(x).map(Value::Number).unwrap_or(Value::Null)
            }
            rusqlite::types::ValueRef::Text(t) => Value::from(String::from_utf8_lossy(t).to_string()),
            rusqlite::types::ValueRef::Blob(_) => Value::Null,
        };
        m.insert(c.clone(), v);
    }
    Ok(m)
}

impl Store {
    /// Open (creating, migrating or repairing if needed) the database at `path`. The schema is
    /// checked with read-only queries and only changed when something is missing, whatever
    /// `user_version` says, so routine opens (marks, the API) take no write lock for DDL.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            if !dir.exists() {
                create_private_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
            }
        }
        let new = !path.exists();
        if new {
            // create the file 0600 up front (SQLite gives -wal/-shm the same mode), so the history
            // is never readable by others, not even between creation and the chmod below
            match create_new_private(&path) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e).with_context(|| format!("creating {}", path.display())),
            }
        }
        let conn = Connection::open(&path).with_context(|| format!("opening {}", path.display()))?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        if new {
            conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
        }
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        init_schema(&conn)?;
        // the history is private to the user, including databases created by older versions
        for suffix in ["", "-wal", "-shm"] {
            let mut p = path.clone().into_os_string();
            p.push(suffix);
            restrict_file(Path::new(&p));
        }
        Ok(Self { conn, path })
    }

    /// A private in-memory database with the current schema. Used to turn a live [`Snapshot`]
    /// into a row with exactly the columns of an on-disk export (see `benchit-panel` exports).
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        init_schema(&conn)?;
        Ok(Self { conn, path: PathBuf::from(":memory:") })
    }

    /// Open read-only (for API/CLI queries while the daemon writes).
    pub fn open_readonly(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if !path.exists() {
            return Err(Unavailable(format!("no database at {} (is the daemon running?)", path.display())).into());
        }
        let conn = Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| Unavailable(format!("opening {}: {e}", path.display())))?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version > SCHEMA_VERSION {
            bail!("database schema v{version} was written by a newer benchit-telemetry (this build understands up to v{SCHEMA_VERSION})");
        }
        // The full schema check is a dozen queries; the API opens a connection per request, so
        // remember files that passed, by device, inode and birth time: a deleted file's inode can
        // be reused by a new (possibly incomplete) file, but the new file has a new birth time.
        // Without a birth time (filesystems that don't record one) nothing is cached.
        static CURRENT: std::sync::Mutex<Vec<(u64, u64, std::time::SystemTime)>> = std::sync::Mutex::new(Vec::new());
        let id = file_identity(&path);
        let known = id.is_some_and(|id| CURRENT.lock().is_ok_and(|c| c.contains(&id)));
        if version < SCHEMA_VERSION || !(known || schema_is_current(&conn)?) {
            return Err(Unavailable(
                "database schema is older than this build or incomplete; start the daemon (or any writing command) once to migrate it".into(),
            )
            .into());
        }
        if let (false, Some(id), Ok(mut c)) = (known, id, CURRENT.lock()) {
            if c.len() >= 64 {
                c.clear();
            }
            c.push(id);
        }
        Ok(Self { conn, path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute("INSERT OR REPLACE INTO meta VALUES(?1, ?2)", params![key, value])?;
        Ok(())
    }

    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self.conn.query_row("SELECT value FROM meta WHERE key=?1", [key], |r| r.get(0)).optional()?)
    }

    /// Cost per kWh from the settings, or [`crate::energy::DEFAULT_COST_PER_KWH`] when unset.
    pub fn cost_per_kwh(&self) -> Result<f64> {
        Ok(energy::parse_cost(self.meta(energy::COST_META_KEY)?.as_deref()))
    }

    /// Save the cost per kWh (see [`energy::validate_cost`]); returns the stored value.
    pub fn set_cost_per_kwh(&self, v: f64) -> Result<f64> {
        let v = energy::validate_cost(v).map_err(bad)?;
        self.set_meta(energy::COST_META_KEY, &v.to_string())?;
        Ok(v)
    }

    /// The `est_total_w` samples with `from <= ts <= to`, for energy integrals.
    pub fn power_series(&self, from: i64, to: i64) -> Result<energy::PowerSeries> {
        let mut st = self.conn.prepare(
            "SELECT ts, est_total_w FROM samples WHERE ts BETWEEN ?1 AND ?2 AND est_total_w IS NOT NULL ORDER BY ts",
        )?;
        let pts = st.query_map(params![from, to], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?)))?;
        let pts = pts.collect::<rusqlite::Result<Vec<_>>>()?;
        let interval: f64 =
            self.meta("sample_interval_s")?.and_then(|v| v.parse().ok()).filter(|v: &f64| *v > 0.0).unwrap_or(10.0);
        Ok(energy::PowerSeries::new(pts, (3.0 * interval) as i64))
    }

    /// Energy and cost for the last 24 hours, 7 days and 30 days, and the 24 hour forecast.
    pub fn energy_report(&self, now: i64) -> Result<energy::EnergyReport> {
        let longest = energy::WINDOWS.iter().map(|w| w.1).max().unwrap_or(0);
        let series = self.power_series(now - longest, now)?;
        let retain = self.meta("retain_days")?.and_then(|v| v.parse::<u32>().ok());
        Ok(energy::report(&series, now, self.cost_per_kwh()?, retain))
    }

    /// Insert one snapshot (replacing any row with the same host and second).
    pub fn insert(&mut self, s: &Snapshot) -> Result<()> {
        let tx = self.conn.transaction()?;
        let root = s.fs("root");
        let home = s.fs("home");
        let fans = (!s.fans.is_empty()).then(|| serde_json::to_string(&s.fans)).transpose()?;
        let flags = (!s.flags.is_empty()).then(|| s.flags.join(" "));
        let bat = s.battery.as_ref();
        tx.execute(
            &format!("INSERT OR REPLACE INTO samples({SAMPLE_COLS}) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,\
             ?20,?21,?22,?23,?24,?25,?26,?27,?28,?29,?30,?31,?32,?33,?34,?35,?36,?37,?38,?39,?40,?41)"),
            rusqlite::params![
                s.ts,
                s.host,
                s.cpu.temp_c,
                s.cpu.temp2_c,
                s.cpu.temp3_c,
                s.cpu.util_pct,
                s.cpu.mhz,
                s.cpu.load1,
                s.cpu.pkg_w,
                s.cpu.platform_w,
                s.gpu_total_w,
                s.est_total_w,
                s.mem.total_mb,
                s.mem.avail_mb,
                s.mem.used_pct,
                s.mem.swap_used_mb,
                s.mem.majflt_s,
                s.mem.swpin_s,
                s.mem.swpout_s,
                root.map(|f| f.used_gb),
                root.map(|f| f.total_gb),
                root.map(|f| f.used_pct),
                home.map(|f| f.used_gb),
                home.map(|f| f.total_gb),
                home.map(|f| f.used_pct),
                s.disk.read_mbs,
                s.disk.write_mbs,
                s.disk.busy_pct,
                s.net.rx_mbs,
                s.net.tx_mbs,
                bat.and_then(|b| b.pct),
                bat.and_then(|b| b.watts),
                bat.and_then(|b| b.ac_online.map(i64::from)),
                fans,
                s.top_proc,
                flags,
                s.uptime_s,
                s.cpu.pkg_src,
                s.nvme_temp_c,
                s.npus.iter().filter_map(|n| n.busy_pct).reduce(f64::max),
                s.npus.iter().filter_map(|n| n.mhz).reduce(f64::max),
            ],
        )?;
        for (i, d) in s.nvme.iter().enumerate() {
            let sensors = (!d.sensors.is_empty()).then(|| serde_json::to_string(&d.sensors)).transpose()?;
            tx.execute(
                &format!("INSERT OR REPLACE INTO nvme_samples({NVME_COLS}) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)"),
                rusqlite::params![s.ts, s.host, i as i64, d.name, d.model, d.composite_c, sensors, d.source],
            )?;
        }
        for n in &s.npus {
            tx.execute(
                &format!(
                    "INSERT OR REPLACE INTO npu_samples({NPU_COLS}) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)"
                ),
                rusqlite::params![
                    s.ts,
                    s.host,
                    n.idx,
                    n.driver,
                    n.name,
                    n.state,
                    n.busy_pct,
                    n.mhz,
                    n.max_mhz,
                    n.power_w,
                    n.mem_used_mb,
                    n.fw_version
                ],
            )?;
        }
        for g in &s.gpus {
            tx.execute(
                &format!("INSERT OR REPLACE INTO gpu_samples({GPU_COLS}) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)"),
                rusqlite::params![
                    s.ts,
                    s.host,
                    g.idx,
                    g.name,
                    g.temp_c,
                    g.power_w,
                    g.power_limit_w,
                    g.util_pct,
                    g.vram_used_mb,
                    g.vram_total_mb,
                    g.sm_mhz,
                    g.mem_mhz,
                    g.fan_pct,
                    g.pstate,
                    g.clk_event_reasons,
                    g.vendor,
                    g.integrated.map(i64::from),
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Delete samples older than `retain_days`; returns the number of sample rows removed.
    /// Benchmark marks are tiny and are the benchmark record, so they are kept (see [`Store::prune_marks`]).
    pub fn prune(&self, retain_days: u32, now: i64) -> Result<usize> {
        let cut = now - i64::from(retain_days) * 86400;
        let n = self.conn.execute("DELETE FROM samples WHERE ts < ?1", [cut])?;
        self.conn.execute("DELETE FROM gpu_samples WHERE ts < ?1", [cut])?;
        self.conn.execute("DELETE FROM nvme_samples WHERE ts < ?1", [cut])?;
        self.conn.execute("DELETE FROM npu_samples WHERE ts < ?1", [cut])?;
        self.conn.execute_batch("PRAGMA incremental_vacuum; PRAGMA wal_checkpoint(TRUNCATE);")?;
        Ok(n)
    }

    /// Delete marks that started more than `days` ago (opt-in; `prune` never does this).
    pub fn prune_marks(&self, days: u32, now: i64) -> Result<usize> {
        let cut = (now - i64::from(days) * 86400) as f64;
        Ok(self.conn.execute("DELETE FROM marks WHERE t_start < ?1", [cut])?)
    }

    pub fn count(&self) -> Result<i64> {
        Ok(self.conn.query_row("SELECT count(*) FROM samples", [], |r| r.get(0))?)
    }

    pub fn status(&self) -> Result<Status> {
        let (samples, first_ts, last_ts) =
            self.conn.query_row("SELECT count(*), min(ts), max(ts) FROM samples", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?;
        let gpu_samples = self.conn.query_row("SELECT count(*) FROM gpu_samples", [], |r| r.get(0))?;
        let schema_version = self.conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        Ok(Status {
            path: self.path.display().to_string(),
            size_bytes: std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0),
            samples,
            gpu_samples,
            first_ts,
            last_ts,
            schema_version,
        })
    }

    /// Resolve a time expression (see [`parse_time`] for the grammar); only timestamp strings
    /// go through SQLite, for local-time conversion.
    pub fn resolve_time(&self, expr: &str, now: i64) -> Result<i64> {
        match parse_time(expr, now)? {
            Parsed::At(t) => Ok(t),
            Parsed::DateTime(dt) => {
                let v: Option<i64> =
                    self.conn
                        .query_row("SELECT CAST(strftime('%s', ?1, 'utc') AS INTEGER)", [dt.as_str()], |r| r.get(0))?;
                v.ok_or_else(|| bad(format!("cannot parse time {expr:?}")))
            }
        }
    }

    /// Format unix seconds as local `YYYY-MM-DD HH:MM:SS` (uses SQLite's localtime).
    pub fn local_time(&self, ts: f64) -> String {
        self.conn
            .query_row("SELECT datetime(?1, 'unixepoch', 'localtime')", [ts], |r| r.get::<_, String>(0))
            .unwrap_or_else(|_| ts.to_string())
    }

    /// Rows from `samples` between `from` and `to` (inclusive). With `step` > 0, numeric fields
    /// are averaged into buckets of `step` seconds. `fields` empty = all numeric + text fields.
    pub fn history(
        &self,
        from: i64,
        to: i64,
        fields: &[String],
        step: i64,
        limit: usize,
    ) -> Result<Vec<Map<String, Value>>> {
        let all: Vec<String> = SAMPLE_FIELDS.iter().chain(SAMPLE_TEXT_FIELDS).map(|s| s.to_string()).collect();
        let fields: Vec<String> = if fields.is_empty() { all } else { fields.to_vec() };
        for f in &fields {
            if !SAMPLE_FIELDS.contains(&f.as_str()) && !SAMPLE_TEXT_FIELDS.contains(&f.as_str()) {
                return Err(bad(format!("unknown field {f:?}")));
            }
        }
        let (sql, cols) = if step > 0 {
            let sel: Vec<String> = fields
                .iter()
                .map(|f| {
                    if SAMPLE_FIELDS.contains(&f.as_str()) {
                        format!("avg({f}) AS {f}")
                    } else {
                        format!("max({f}) AS {f}")
                    }
                })
                .collect();
            (
                format!(
                    "SELECT (ts/{step})*{step} AS bucket, count(*) AS n, {} FROM samples WHERE ts BETWEEN ?1 AND ?2 \
                     GROUP BY bucket ORDER BY bucket LIMIT ?3",
                    sel.join(", ")
                ),
                ["ts".to_string(), "n".to_string()].into_iter().chain(fields.iter().cloned()).collect::<Vec<_>>(),
            )
        } else {
            (
                format!(
                    "SELECT ts, {} FROM samples WHERE ts BETWEEN ?1 AND ?2 ORDER BY ts LIMIT ?3",
                    fields.join(", ")
                ),
                std::iter::once("ts".to_string()).chain(fields.iter().cloned()).collect(),
            )
        };
        let mut st = self.conn.prepare(&sql)?;
        let rows = st.query_map(params![from, to, limit as i64], |r| row_to_map(r, &cols))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Number of distinct devices (`idx`) with rows in `from..=to` (only `idx` when given).
    pub fn device_count(&self, table: DeviceTable, from: i64, to: i64, idx: Option<u32>) -> Result<usize> {
        let n: i64 = self.conn.query_row(
            &format!(
                "SELECT count(DISTINCT idx) FROM {} WHERE ts BETWEEN ?1 AND ?2 AND (?3 IS NULL OR idx = ?3)",
                table.table()
            ),
            params![from, to, idx],
            |r| r.get(0),
        )?;
        Ok(usize::try_from(n).unwrap_or(0))
    }

    /// Rows from `gpu_samples`, optionally for one GPU and bucketed like [`Store::history`].
    pub fn gpu_history(
        &self,
        from: i64,
        to: i64,
        idx: Option<u32>,
        step: i64,
        limit: usize,
    ) -> Result<Vec<Map<String, Value>>> {
        let idx_filter = idx.map(|i| format!(" AND idx = {i}")).unwrap_or_default();
        let (sql, cols): (String, Vec<String>) = if step > 0 {
            let sel: Vec<String> = GPU_FIELDS.iter().map(|f| format!("avg({f}) AS {f}")).collect();
            (
                format!(
                    "SELECT (ts/{step})*{step} AS bucket, idx, max(name), count(*), {} FROM gpu_samples \
                     WHERE ts BETWEEN ?1 AND ?2{idx_filter} GROUP BY bucket, idx ORDER BY bucket, idx LIMIT ?3",
                    sel.join(", ")
                ),
                ["ts", "idx", "name", "n"]
                    .iter()
                    .map(|s| s.to_string())
                    .chain(GPU_FIELDS.iter().map(|s| s.to_string()))
                    .collect(),
            )
        } else {
            (
                format!(
                    "SELECT ts, idx, name, {}, pstate, clk_event_reasons FROM gpu_samples \
                     WHERE ts BETWEEN ?1 AND ?2{idx_filter} ORDER BY ts, idx LIMIT ?3",
                    GPU_FIELDS.join(", ")
                ),
                ["ts", "idx", "name"]
                    .iter()
                    .map(|s| s.to_string())
                    .chain(GPU_FIELDS.iter().map(|s| s.to_string()))
                    .chain(["pstate", "clk_event_reasons"].iter().map(|s| s.to_string()))
                    .collect(),
            )
        };
        let mut st = self.conn.prepare(&sql)?;
        let rows = st.query_map(params![from, to, limit as i64], |r| row_to_map(r, &cols))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Rows from `nvme_samples` (one per drive per sample), bucketed like [`Store::gpu_history`].
    pub fn nvme_history(&self, from: i64, to: i64, step: i64, limit: usize) -> Result<Vec<Map<String, Value>>> {
        self.aux_history(
            "nvme_samples",
            &["name", "model", "source"],
            NVME_FIELDS,
            "sensors_json",
            from,
            to,
            step,
            limit,
        )
    }

    /// Rows from `npu_samples` (one per NPU per sample), bucketed like [`Store::gpu_history`].
    pub fn npu_history(&self, from: i64, to: i64, step: i64, limit: usize) -> Result<Vec<Map<String, Value>>> {
        self.aux_history("npu_samples", &["driver", "name", "state"], NPU_FIELDS, "fw_version", from, to, step, limit)
    }

    #[allow(clippy::too_many_arguments)]
    fn aux_history(
        &self,
        table: &str,
        texts: &[&str],
        nums: &[&str],
        extra_text: &str,
        from: i64,
        to: i64,
        step: i64,
        limit: usize,
    ) -> Result<Vec<Map<String, Value>>> {
        let (sql, cols): (String, Vec<String>) = if step > 0 {
            let sel: Vec<String> = nums.iter().map(|f| format!("avg({f}) AS {f}")).collect();
            let tsel: Vec<String> = texts.iter().map(|f| format!("max({f})")).collect();
            (
                format!(
                    "SELECT (ts/{step})*{step} AS bucket, idx, {}, count(*), {} FROM {table} \
                     WHERE ts BETWEEN ?1 AND ?2 GROUP BY bucket, idx ORDER BY bucket, idx LIMIT ?3",
                    tsel.join(", "),
                    sel.join(", ")
                ),
                ["ts", "idx"]
                    .iter()
                    .map(|s| s.to_string())
                    .chain(texts.iter().map(|s| s.to_string()))
                    .chain(std::iter::once("n".to_string()))
                    .chain(nums.iter().map(|s| s.to_string()))
                    .collect(),
            )
        } else {
            (
                format!(
                    "SELECT ts, idx, {}, {}, {extra_text} FROM {table} WHERE ts BETWEEN ?1 AND ?2 ORDER BY ts, idx LIMIT ?3",
                    texts.join(", "),
                    nums.join(", ")
                ),
                ["ts", "idx"]
                    .iter()
                    .map(|s| s.to_string())
                    .chain(texts.iter().map(|s| s.to_string()))
                    .chain(nums.iter().map(|s| s.to_string()))
                    .chain(std::iter::once(extra_text.to_string()))
                    .collect(),
            )
        };
        let mut st = self.conn.prepare(&sql)?;
        let rows = st.query_map(params![from, to, limit as i64], |r| row_to_map(r, &cols))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// min/avg/p95/max per metric plus an energy estimate (trapezoidal integral of `est_total_w`,
    /// skipping gaps longer than three sample intervals).
    pub fn summary(&self, from: i64, to: i64) -> Result<Summary> {
        let mut metrics = Vec::new();
        let mut samples = 0usize;
        let mut st = self.conn.prepare(&format!(
            "SELECT ts, {} FROM samples WHERE ts BETWEEN ?1 AND ?2 ORDER BY ts",
            SUMMARY_FIELDS.join(", ")
        ))?;
        let interval: f64 =
            self.meta("sample_interval_s")?.and_then(|v| v.parse().ok()).filter(|v: &f64| *v > 0.0).unwrap_or(10.0);
        let max_gap = (3.0 * interval) as i64;
        let pos = |name: &str| SUMMARY_FIELDS.iter().position(|f| *f == name);
        let (est_i, plat_i, gpu_i, pkg_i) =
            (pos("est_total_w"), pos("platform_w"), pos("gpu_total_w"), pos("cpu_pkg_w"));
        let mut cols: Vec<Vec<f64>> = vec![Vec::new(); SUMMARY_FIELDS.len()];
        // (ts, watts) series for the integrals
        let mut est: Vec<(i64, f64)> = Vec::new();
        let mut plat: Vec<(i64, f64)> = Vec::new();
        let mut rows = st.query(params![from, to])?;
        while let Some(r) = rows.next()? {
            samples += 1;
            let ts: i64 = r.get(0)?;
            for (i, col) in cols.iter_mut().enumerate() {
                if let Some(v) = r.get::<_, Option<f64>>(i + 1)? {
                    col.push(v);
                    if Some(i) == est_i {
                        est.push((ts, v));
                    }
                    if Some(i) == plat_i {
                        plat.push((ts, v));
                    }
                }
            }
        }
        let has = |i: Option<usize>| i.is_some_and(|i| !cols[i].is_empty());
        let mut energy_sources = Vec::new();
        if has(gpu_i) {
            energy_sources.push("gpu".to_string());
        }
        if has(pkg_i) {
            energy_sources.push("cpu_pkg".to_string());
        }
        for (i, col) in cols.into_iter().enumerate() {
            if let Some(s) = stats(SUMMARY_FIELDS[i], col) {
                metrics.push(s);
            }
        }
        let (energy, coverage_s) = integrate(&est, max_gap);
        let (plat_energy, _) = integrate(&plat, max_gap);
        let energy_est_wh = energy;
        let platform_energy_est_wh = plat_energy;
        // per-GPU statistics from one pass over the window (rows arrive grouped by GPU)
        let mut gpus: Vec<(u32, Vec<Stats>)> = Vec::new();
        {
            let mut q = self.conn.prepare(&format!(
                "SELECT idx, {} FROM gpu_samples WHERE ts BETWEEN ?1 AND ?2 ORDER BY idx",
                GPU_FIELDS.join(", ")
            ))?;
            let mut rows = q.query(params![from, to])?;
            let mut cur: Option<(u32, Vec<Vec<f64>>)> = None;
            let finish = |(idx, cols): (u32, Vec<Vec<f64>>)| {
                let st: Vec<Stats> =
                    cols.into_iter().enumerate().filter_map(|(i, c)| stats(GPU_FIELDS[i], c)).collect();
                (idx, st)
            };
            while let Some(r) = rows.next()? {
                let idx: u32 = r.get(0)?;
                if cur.as_ref().is_some_and(|(i, _)| *i != idx) {
                    gpus.extend(cur.take().map(finish));
                }
                let (_, cols) = cur.get_or_insert_with(|| (idx, vec![Vec::new(); GPU_FIELDS.len()]));
                for (i, col) in cols.iter_mut().enumerate() {
                    if let Some(v) = r.get::<_, Option<f64>>(i + 1)? {
                        col.push(v);
                    }
                }
            }
            gpus.extend(cur.take().map(finish));
        }
        Ok(Summary {
            from,
            to,
            samples,
            energy_est_wh,
            energy_sources,
            coverage_s,
            platform_energy_est_wh,
            metrics,
            gpus,
        })
    }

    pub fn mark_start(&self, host: &str, name: &str, t: f64, cmd: Option<&str>) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO marks(host, name, t_start, cmd) VALUES(?1, ?2, ?3, ?4)",
            params![host, name, t, cmd],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Close the newest open mark named `name` (on `host` when given); returns its id if one was open.
    pub fn mark_end(&self, host: Option<&str>, name: &str, t: f64, exit_code: Option<i32>) -> Result<Option<i64>> {
        // One statement, so two callers closing the same name cannot both be told they closed it.
        let id: Option<i64> = self
            .conn
            .query_row(
                "UPDATE marks SET t_end=?3, exit_code=?4, note=NULL \
                 WHERE id = (SELECT max(id) FROM marks WHERE name=?1 AND t_end IS NULL AND (?2 IS NULL OR host=?2)) \
                 AND t_end IS NULL RETURNING id",
                params![name, host, t, exit_code],
                |r| r.get(0),
            )
            .optional()?;
        Ok(id)
    }

    /// Close mark `id`. Returns `false` (and changes nothing) if it does not exist or is already
    /// closed; use [`Store::mark_exists`] to tell the two apart.
    pub fn mark_end_id(&self, id: i64, t: f64, exit_code: Option<i32>, note: Option<&str>) -> Result<bool> {
        let n = self.conn.execute(
            "UPDATE marks SET t_end=?1, exit_code=?2, note=?4 WHERE id=?3 AND t_end IS NULL",
            params![t, exit_code, id, note],
        )?;
        Ok(n == 1)
    }

    pub fn mark_exists(&self, id: i64) -> Result<bool> {
        Ok(self.conn.query_row("SELECT count(*) FROM marks WHERE id=?1", [id], |r| r.get::<_, i64>(0))? > 0)
    }

    pub fn marks(&self, limit: usize) -> Result<Vec<Mark>> {
        self.marks_where("1=1", params![], limit)
    }

    fn marks_where(&self, cond: &str, args: &[&dyn rusqlite::ToSql], limit: usize) -> Result<Vec<Mark>> {
        let mut st = self.conn.prepare(&format!(
            "SELECT id, host, name, t_start, t_end, cmd, exit_code, note FROM marks WHERE {cond} ORDER BY id DESC LIMIT {}",
            limit as i64
        ))?;
        let v = st
            .query_map(args, |r| {
                Ok(Mark {
                    id: r.get(0)?,
                    host: r.get(1)?,
                    name: r.get(2)?,
                    t_start: r.get(3)?,
                    t_end: r.get(4)?,
                    cmd: r.get(5)?,
                    exit_code: r.get(6)?,
                    note: r.get(7)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(v)
    }

    /// Newest mark with this name (any host).
    pub fn mark_by_name(&self, name: &str) -> Result<Option<Mark>> {
        Ok(self.marks_where("name=?1", params![name], 1)?.into_iter().next())
    }

    pub fn mark_by_id(&self, id: i64) -> Result<Option<Mark>> {
        Ok(self.marks_where("id=?1", params![id], 1)?.into_iter().next())
    }

    /// Write `samples_wide` rows between `from` and `to` as CSV.
    pub fn export_csv(&self, from: i64, to: i64, out: &mut dyn std::io::Write) -> Result<usize> {
        let mut st = self.conn.prepare("SELECT * FROM samples_wide WHERE ts BETWEEN ?1 AND ?2 ORDER BY ts")?;
        let cols: Vec<String> = st.column_names().map(|s| s.to_string()).collect();
        writeln!(out, "{}", cols.join(","))?;
        let mut rows = st.query(params![from, to])?;
        let mut n = 0;
        while let Some(r) = rows.next()? {
            let mut cells = Vec::with_capacity(cols.len());
            for i in 0..cols.len() {
                cells.push(match r.get_ref(i)? {
                    rusqlite::types::ValueRef::Null => String::new(),
                    rusqlite::types::ValueRef::Integer(x) => x.to_string(),
                    rusqlite::types::ValueRef::Real(x) => x.to_string(),
                    rusqlite::types::ValueRef::Text(t) => csv_escape(&String::from_utf8_lossy(t)),
                    rusqlite::types::ValueRef::Blob(_) => String::new(),
                });
            }
            writeln!(out, "{}", cells.join(","))?;
            n += 1;
        }
        Ok(n)
    }

    /// Write `samples_wide` rows in `from..=to` as a pretty JSON array of objects.
    pub fn export_json(&self, from: i64, to: i64, out: &mut dyn std::io::Write) -> Result<usize> {
        let mut st = self.conn.prepare("SELECT * FROM samples_wide WHERE ts BETWEEN ?1 AND ?2 ORDER BY ts")?;
        let cols: Vec<String> = st.column_names().map(|s| s.to_string()).collect();
        let mut rows = st.query(params![from, to])?;
        // streamed row by row: a long window must not be held in memory as one JSON value
        let mut n = 0usize;
        write!(out, "[")?;
        while let Some(r) = rows.next()? {
            let mut obj = Map::new();
            for (i, name) in cols.iter().enumerate() {
                let v = match r.get_ref(i)? {
                    rusqlite::types::ValueRef::Null => Value::Null,
                    rusqlite::types::ValueRef::Integer(x) => Value::from(x),
                    rusqlite::types::ValueRef::Real(x) => Value::from(x),
                    rusqlite::types::ValueRef::Text(t) => Value::from(String::from_utf8_lossy(t).into_owned()),
                    rusqlite::types::ValueRef::Blob(_) => Value::Null,
                };
                obj.insert(name.clone(), v);
            }
            write!(out, "{}\n  ", if n == 0 { "" } else { "," })?;
            serde_json::to_writer(&mut *out, &Value::Object(obj))?;
            n += 1;
        }
        writeln!(out, "{}]", if n == 0 { "" } else { "\n" })?;
        Ok(n)
    }
}

/// Write a CSV or JSON export of `from..=to` under `<data_dir>/exports/`.
///
/// The file is named `telemetry-<tag>-<UTC timestamp>.{csv,json}` and created with mode 0600.
pub fn export_to_dir(
    store: &Store,
    data_dir: &Path,
    from: i64,
    to: i64,
    tag: &str,
    kind: crate::prefs::ExportKind,
    now: i64,
) -> Result<PathBuf> {
    let dir = data_dir.join(crate::paths::EXPORTS_DIR);
    create_private_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let stem = format!("telemetry-{tag}-{}", crate::timefmt::compact_utc(now));
    // created 0600 and never through an existing file or symlink; `-2`, `-3`, ... on a clash
    let mut created = None;
    for i in 1..100 {
        let name = if i == 1 { format!("{stem}.{}", kind.ext()) } else { format!("{stem}-{i}.{}", kind.ext()) };
        let p = dir.join(name);
        match create_new_private(&p) {
            Ok(f) => {
                created = Some((p, f));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).with_context(|| format!("create {}", p.display())),
        }
    }
    let (path, file) = created.with_context(|| format!("too many exports named {stem} in {}", dir.display()))?;
    let mut f = std::io::BufWriter::new(file);
    match kind {
        crate::prefs::ExportKind::Csv => store.export_csv(from, to, &mut f)?,
        crate::prefs::ExportKind::Json => store.export_json(from, to, &mut f)?,
    };
    f.flush().with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

/// Quote a text cell for CSV, and neutralize spreadsheet formula injection (`=`, `+`, `-`, `@`,
/// tab or CR at the start of text such as `top_proc` or a mark's command line).
fn csv_escape(s: &str) -> String {
    let mut cell = s.to_string();
    if cell.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        cell.insert(0, '\'');
    }
    if cell.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", cell.replace('"', "\"\""))
    } else {
        cell
    }
}

/// Make a freshly created data file private (0600). On Windows the per-user data directory
/// (`%LOCALAPPDATA%`) already limits access to the user, so there is nothing to change.
fn restrict_file(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// `create_dir_all`, with mode 0700 for the directories it creates on Unix.
fn create_private_dir_all(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(dir)
}

/// Create a new file for writing, mode 0600 on Unix, failing if it exists.
fn create_new_private(path: &Path) -> std::io::Result<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)
}

/// Device, inode and birth time of `path`, where the platform has them (nothing is cached
/// without one).
fn file_identity(path: &Path) -> Option<(u64, u64, std::time::SystemTime)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path).ok().and_then(|m| Some((m.dev(), m.ino(), m.created().ok()?)))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// Result of [`parse_time`].
#[derive(Debug, PartialEq)]
pub enum Parsed {
    /// Resolved to unix seconds.
    At(i64),
    /// A validated `YYYY-MM-DD[ T]HH:MM[:SS][Z|±HH:MM]` string that SQLite should convert to UTC
    /// (local time unless it carries an explicit zone).
    DateTime(String),
}

const MAX_SPAN_S: f64 = 3.2e9; // ~100 years: anything larger is a typo, not a window

/// Parse a time expression.
///
/// * `now`, or empty: the current time.
/// * `-15m`, `-90s`, `-2h`, `-7d`, `-1w`, `-90`: that long ago. A unit without the minus (`2h`)
///   also means "2 h ago".
/// * a bare number of at least 1e8: unix seconds. Smaller bare numbers are rejected as ambiguous
///   (use `-90s`); so are non-finite or absurd values.
/// * `YYYY-MM-DD HH:MM[:SS]` (or with `T`), local time; a trailing `Z` or `±HH:MM` makes it absolute.
pub fn parse_time(expr: &str, now: i64) -> Result<Parsed> {
    let e = expr.trim();
    if e.is_empty() || e == "now" {
        return Ok(Parsed::At(now));
    }
    let has_unit = e.chars().last().is_some_and(|c| c.is_ascii_alphabetic());
    let rel = e.strip_prefix('-');
    if rel.is_some() || has_unit {
        let body = rel.unwrap_or(e);
        if let Some(d) = crate::timefmt::parse_duration(body) {
            if d.is_finite() && d <= MAX_SPAN_S {
                return Ok(Parsed::At(now - d as i64));
            }
            return Err(bad(format!("duration {expr:?} is out of range")));
        }
    }
    if let Ok(v) = e.parse::<f64>() {
        if !v.is_finite() {
            return Err(bad(format!("{expr:?} is not a finite time")));
        }
        if (1e8..1e11).contains(&v) {
            return Ok(Parsed::At(v as i64));
        }
        return Err(bad(format!(
            "bare number {expr:?} is ambiguous: unix seconds must be >= 1e8; use -{e}s for \"{e} seconds ago\""
        )));
    }
    if looks_like_datetime(e) {
        return Ok(Parsed::DateTime(e.replace('T', " ")));
    }
    Err(bad(format!("cannot parse time {expr:?} (use unix seconds, -15m, now, or 'YYYY-MM-DD HH:MM[:SS][Z|+HH:MM]')")))
}

fn looks_like_datetime(e: &str) -> bool {
    let b = e.as_bytes();
    let d = |i: usize| b.get(i).is_some_and(u8::is_ascii_digit);
    if !(d(0)
        && d(1)
        && d(2)
        && d(3)
        && b.get(4) == Some(&b'-')
        && d(5)
        && d(6)
        && b.get(7) == Some(&b'-')
        && d(8)
        && d(9))
    {
        return false;
    }
    if b.len() == 10 {
        return true; // date only: midnight
    }
    if !matches!(b.get(10), Some(b' ') | Some(b'T')) || !(d(11) && d(12) && b.get(13) == Some(&b':') && d(14) && d(15))
    {
        return false;
    }
    let mut i = 16;
    if b.get(i) == Some(&b':') {
        if !(d(17) && d(18)) {
            return false;
        }
        i = 19;
        if b.get(i) == Some(&b'.') {
            i += 1;
            let start = i;
            while d(i) {
                i += 1;
            }
            if i == start {
                return false;
            }
        }
    }
    match &e[i..] {
        "" | "Z" | "z" => true,
        z => {
            let zb = z.as_bytes();
            zb.len() == 6
                && matches!(zb[0], b'+' | b'-')
                && zb[1].is_ascii_digit()
                && zb[2].is_ascii_digit()
                && zb[3] == b':'
                && zb[4].is_ascii_digit()
                && zb[5].is_ascii_digit()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::*;

    fn snap(ts: i64, w: f64) -> Snapshot {
        Snapshot {
            ts,
            host: "test".into(),
            cpu: Cpu { temp_c: Some(50.0 + w / 10.0), util_pct: Some(w), pkg_w: Some(w), ..Default::default() },
            gpus: vec![Gpu {
                idx: 0,
                name: "GPU A".into(),
                power_w: Some(w),
                temp_c: Some(40.0),
                ..Default::default()
            }],
            gpu_total_w: Some(w),
            est_total_w: Some(2.0 * w),
            fans: vec![Fan { name: "cpu".into(), rpm: 900 }],
            flags: vec!["WARN_X".into()],
            ..Default::default()
        }
    }

    #[test]
    fn roundtrip_history_summary_prune() {
        let d = tempfile::tempdir().unwrap();
        let mut s = Store::open(d.path().join("m.db")).unwrap();
        for i in 0..10 {
            s.insert(&snap(1_000_000 + i * 10, i as f64 * 10.0)).unwrap();
        }
        assert_eq!(s.count().unwrap(), 10);
        let h = s.history(1_000_000, 1_000_100, &["cpu_util_pct".into(), "flags".into()], 0, 100).unwrap();
        assert_eq!(h.len(), 10);
        assert_eq!(h[1]["cpu_util_pct"], serde_json::json!(10.0));
        assert_eq!(h[1]["flags"], serde_json::json!("WARN_X"));
        let b = s.history(1_000_000, 1_000_100, &["cpu_util_pct".into()], 50, 100).unwrap();
        assert_eq!(b.len(), 2);
        assert_eq!(b[0]["n"], serde_json::json!(5));
        let g = s.gpu_history(1_000_000, 1_000_100, Some(0), 0, 100).unwrap();
        assert_eq!(g.len(), 10);
        let sm = s.summary(1_000_000, 1_000_090).unwrap();
        assert_eq!(sm.samples, 10);
        let u = sm.metrics.iter().find(|m| m.field == "cpu_util_pct").unwrap();
        assert_eq!((u.min, u.max, u.avg), (0.0, 90.0, 45.0));
        // est_total_w = 2*w, w from 0..90 over 90 s => avg 90 W * 90 s = 2.25 Wh
        assert!((sm.energy_est_wh.unwrap() - 2.25).abs() < 1e-9);
        assert_eq!(sm.coverage_s, 90);
        assert_eq!(sm.energy_sources, vec!["gpu", "cpu_pkg"]);
        assert_eq!(sm.gpus.len(), 1);
        let removed = s.prune(30, 1_000_050 + 30 * 86400).unwrap();
        assert_eq!(removed, 5);
        assert_eq!(s.count().unwrap(), 5);
    }

    #[test]
    fn rejects_unknown_fields() {
        let d = tempfile::tempdir().unwrap();
        let s = Store::open(d.path().join("m.db")).unwrap();
        assert!(s.history(0, 1, &["ts; DROP TABLE samples".into()], 0, 10).is_err());
        assert!(validate_fields("cpu_util_pct,bogus", SAMPLE_FIELDS).is_err());
        assert_eq!(validate_fields("cpu_util_pct, load1", SAMPLE_FIELDS).unwrap(), vec!["cpu_util_pct", "load1"]);
    }

    #[test]
    fn marks_lifecycle() {
        let d = tempfile::tempdir().unwrap();
        let s = Store::open(d.path().join("m.db")).unwrap();
        let id = s.mark_start("test", "bench", 100.0, Some("echo hi")).unwrap();
        assert_eq!(s.mark_end(Some("other-host"), "bench", 150.0, Some(0)).unwrap(), None, "wrong host");
        assert_eq!(s.mark_end(Some("test"), "bench", 200.0, Some(0)).unwrap(), Some(id));
        let m = s.mark_by_name("bench").unwrap().unwrap();
        assert_eq!(m.t_end, Some(200.0));
        // a closed mark is never overwritten
        assert!(!s.mark_end_id(id, 999.0, Some(1), None).unwrap());
        assert!(s.mark_exists(id).unwrap());
        assert!(!s.mark_exists(id + 100).unwrap());
        assert_eq!(s.mark_by_name("bench").unwrap().unwrap().t_end, Some(200.0));
        let id2 = s.mark_start("test", "bench", 300.0, None).unwrap();
        assert!(s.mark_end_id(id2, 310.0, Some(130), Some("signal 2")).unwrap());
        assert_eq!(s.mark_by_id(id2).unwrap().unwrap().note.as_deref(), Some("signal 2"));
        // marks outlive the sample retention window
        s.prune(30, 100 + 365 * 86400).unwrap();
        assert_eq!(s.marks(10).unwrap().len(), 2);
        assert_eq!(s.prune_marks(30, 100 + 365 * 86400).unwrap(), 2);
    }

    fn at(e: &str, now: i64) -> i64 {
        match parse_time(e, now).unwrap_or_else(|err| panic!("{e}: {err}")) {
            Parsed::At(t) => t,
            Parsed::DateTime(_) => panic!("{e} is a datetime"),
        }
    }

    #[test]
    fn time_expressions() {
        assert_eq!(at("-15m", 10_000), 10_000 - 900);
        assert_eq!(at("2h", 10_000), 10_000 - 7200, "a unit without '-' means ago");
        assert_eq!(at("-90", 10_000), 10_000 - 90);
        assert_eq!(at("-90s", 10_000), 10_000 - 90);
        assert_eq!(at("now", 77), 77);
        assert_eq!(at("", 77), 77);
        assert_eq!(at("1790000000", 0), 1_790_000_000);
    }

    #[test]
    fn bare_small_numbers_are_not_julian_days() {
        // regression: "90" used to fall through to SQLite's strftime and mean Julian day 90
        for bad in ["90", "3600", "99999999", "0"] {
            let e = parse_time(bad, 1_000_000_000).unwrap_err();
            assert!(e.downcast_ref::<BadRequest>().is_some(), "{bad}: {e}");
            assert!(e.to_string().contains("ambiguous"), "{e}");
        }
    }

    #[test]
    fn non_finite_and_absurd_times_are_rejected() {
        for bad in
            ["inf", "-inf", "nan", "1e30", "-1e30s", "1e30s", "1e12", "9999999999999", "-", "--5m", "5x", "2026-13"]
        {
            assert!(parse_time(bad, 1_000_000_000).is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn datetime_strings_with_zones() {
        let d = tempfile::tempdir().unwrap();
        let s = Store::open(d.path().join("m.db")).unwrap();
        // explicit zones are absolute and independent of the machine's timezone
        assert_eq!(s.resolve_time("2026-03-08T10:00:00Z", 0).unwrap(), 1_772_964_000);
        assert_eq!(s.resolve_time("2026-03-08 03:00:00-07:00", 0).unwrap(), 1_772_964_000);
        assert_eq!(s.resolve_time("2026-03-08T12:00+02:00", 0).unwrap(), 1_772_964_000);
        assert_eq!(s.resolve_time("2026-03-08 10:00:00.250Z", 0).unwrap(), 1_772_964_000);
        // local times resolve to *something* sane (the DST-gap hour shifts forward, per SQLite)
        assert!(s.resolve_time("2026-03-08 02:30", 0).unwrap() > 1_700_000_000);
        assert!(s.resolve_time("2026-01-31 08:00", 0).unwrap() > 1_700_000_000);
        assert!(s.resolve_time("2026-01-31", 0).unwrap() > 1_700_000_000);
        assert!(s.resolve_time("not a time", 0).is_err());
        assert!(s.resolve_time("2026-01-31 25:00 junk", 0).is_err());
    }

    #[test]
    fn energy_skips_gaps_and_reports_coverage() {
        let d = tempfile::tempdir().unwrap();
        let mut s = Store::open(d.path().join("m.db")).unwrap();
        s.set_meta("sample_interval_s", "10").unwrap();
        // 10 W for 30 s, an 8-hour gap, then 10 W for 30 s
        for i in 0..4 {
            s.insert(&snap(1_000_000 + i * 10, 5.0)).unwrap(); // est_total_w = 10 W
        }
        for i in 0..4 {
            s.insert(&snap(1_000_000 + 8 * 3600 + i * 10, 5.0)).unwrap();
        }
        let sm = s.summary(0, 2_000_000).unwrap();
        assert_eq!(sm.coverage_s, 60, "the gap must not be interpolated");
        let wh = sm.energy_est_wh.unwrap();
        assert!((wh - 10.0 * 60.0 / 3600.0).abs() < 1e-9, "{wh}");
        assert_eq!(sm.energy_sources, vec!["gpu", "cpu_pkg"]);
        // a window with a single sample has no energy figure
        assert_eq!(s.summary(1_000_000, 1_000_005).unwrap().energy_est_wh, None);
    }

    #[test]
    fn cost_per_kwh_defaults_persists_and_validates() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("m.db");
        let s = Store::open(&p).unwrap();
        assert_eq!(s.cost_per_kwh().unwrap(), 0.60);
        assert_eq!(s.set_cost_per_kwh(0.1234567).unwrap(), 0.1235);
        for bad in [-1.0, f64::NAN, 1000.0] {
            let e = s.set_cost_per_kwh(bad).unwrap_err();
            assert!(e.downcast_ref::<BadRequest>().is_some(), "{bad}");
        }
        assert_eq!(s.cost_per_kwh().unwrap(), 0.1235, "a rejected value changes nothing");
        drop(s);
        // survives a reopen, and a read-only open sees it
        assert_eq!(Store::open_readonly(&p).unwrap().cost_per_kwh().unwrap(), 0.1235);
        // an unusable stored value reads as the default
        Store::open(&p).unwrap().set_meta(energy::COST_META_KEY, "junk").unwrap();
        assert_eq!(Store::open(&p).unwrap().cost_per_kwh().unwrap(), 0.60);
    }

    #[test]
    fn energy_report_uses_stored_power_and_the_saved_cost() {
        let d = tempfile::tempdir().unwrap();
        let mut s = Store::open(d.path().join("m.db")).unwrap();
        s.set_meta("sample_interval_s", "10").unwrap();
        s.set_meta("retain_days", "30").unwrap();
        let now = 5_000_000;
        // est_total_w is 2 x 50 = 100 W for the last two hours
        for t in (now - 7200..=now).step_by(10) {
            s.insert(&snap(t, 50.0)).unwrap();
        }
        let r = s.energy_report(now).unwrap();
        assert_eq!(r.cost_per_kwh, 0.60);
        let w = &r.windows[0];
        assert!((w.kwh.unwrap() - 0.2).abs() < 1e-9 && (w.cost.unwrap() - 0.12).abs() < 1e-9, "{w:?}");
        assert_eq!(w.coverage_pct, 8.3);
        assert_eq!(r.windows[1].kwh, w.kwh);
        s.set_cost_per_kwh(0.25).unwrap();
        let r = s.energy_report(now).unwrap();
        assert!((r.windows[2].cost.unwrap() - 0.05).abs() < 1e-9);
        assert_eq!(r.forecast.kind, "recent_average");
    }

    #[cfg(unix)]
    #[test]
    fn database_files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("m.db");
        // an older database that was created world-readable
        drop(Store::open(&p).unwrap());
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut s = Store::open(&p).unwrap();
        s.insert(&snap(1_000_000, 1.0)).unwrap();
        for suffix in ["", "-wal", "-shm"] {
            let f = format!("{}{suffix}", p.display());
            if let Ok(m) = std::fs::metadata(&f) {
                assert_eq!(m.permissions().mode() & 0o777, 0o600, "{f}");
            }
        }
    }

    #[test]
    fn fresh_database_is_current_and_reopen_is_cheap() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("m.db");
        drop(Store::open(&p).unwrap());
        let s = Store::open(&p).unwrap();
        assert_eq!(s.status().unwrap().schema_version, SCHEMA_VERSION);
        // the read-only open works against a current database
        assert!(Store::open_readonly(&p).is_ok());
    }

    #[test]
    fn migrates_v1_database_in_place() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("old.db");
        {
            // what the first release created: v1 tables, meta.schema_version=1, user_version 0
            let c = Connection::open(&p).unwrap();
            c.execute_batch(TABLES).unwrap();
            c.execute_batch("DROP INDEX marks_name;").unwrap();
            c.execute("INSERT INTO meta VALUES('schema_version','1')", []).unwrap();
            c.execute("INSERT INTO samples(ts,host,cpu_util_pct) VALUES(1000,'h',42.0)", []).unwrap();
        }
        assert!(Store::open_readonly(&p).is_err(), "read-only open must not pretend an old schema is current");
        let s = Store::open(&p).unwrap();
        assert_eq!(s.status().unwrap().schema_version, SCHEMA_VERSION);
        assert_eq!(s.meta("schema_version").unwrap().as_deref(), Some("3"));
        assert_eq!(s.count().unwrap(), 1, "data survives the migration");
        let idx: i64 =
            s.conn.query_row("SELECT count(*) FROM sqlite_master WHERE name='marks_name'", [], |r| r.get(0)).unwrap();
        assert_eq!(idx, 1);
        assert!(Store::open_readonly(&p).is_ok());
    }

    #[test]
    fn partial_v3_database_is_healed_and_accepts_inserts() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("partial.db");
        write_partial_v3_fixture(&p).unwrap();
        {
            // the fixture really is the broken shape: 38 columns, no v3 tables
            let c = Connection::open(&p).unwrap();
            assert_eq!(table_columns(&c, "samples").unwrap().len(), 38);
            assert!(table_columns(&c, "nvme_samples").unwrap().is_empty());
            assert!(!schema_is_current(&c).unwrap());
        }
        let ro = Store::open_readonly(&p).err().expect("incomplete schema must not be served");
        assert!(ro.downcast_ref::<Unavailable>().is_some(), "503, not a 500: {ro}");

        let mut s = Store::open(&p).unwrap();
        assert_eq!(s.status().unwrap().schema_version, 3);
        assert_eq!(s.meta("schema_version").unwrap().as_deref(), Some("3"));
        {
            let c = Connection::open(&p).unwrap();
            assert!(schema_is_current(&c).unwrap());
            assert_eq!(table_columns(&c, "samples").unwrap().len(), 41);
            assert_eq!(table_columns(&c, "gpu_samples").unwrap().len(), 17);
            let wide = table_columns(&c, "samples_wide").unwrap();
            assert!(wide.iter().any(|c| c == "npu_mhz"), "the view was rebuilt with the new columns");
        }
        // old rows survive; new columns read NULL
        let rows = s.history(0, 2000, &["cpu_util_pct".into(), "nvme_temp_c".into(), "npu_mhz".into()], 0, 10).unwrap();
        assert_eq!((rows[0]["cpu_util_pct"].as_f64(), rows[0]["nvme_temp_c"].as_f64()), (Some(42.0), Some(40.0)));
        assert!(rows[0]["npu_mhz"].is_null());
        // a full snapshot inserts, including the NVMe and NPU rows, and the endpoints' queries work
        let mut sn = snap(2000, 5.0);
        sn.cpu.pkg_src = Some("amdgpu-socket".into());
        sn.nvme_temp_c = Some(41.0);
        sn.nvme = vec![crate::model::Nvme { name: "nvme0".into(), composite_c: Some(41.0), ..Default::default() }];
        sn.npus = vec![crate::model::Npu { idx: 0, busy_pct: Some(3.0), mhz: Some(800.0), ..Default::default() }];
        s.insert(&sn).unwrap();
        assert_eq!(s.count().unwrap(), 2);
        assert_eq!(s.nvme_history(0, 3000, 0, 10).unwrap().len(), 1);
        assert_eq!(s.npu_history(0, 3000, 0, 10).unwrap().len(), 1);
        let h = s.history(1500, 3000, &["cpu_pkg_src".into(), "npu_busy_pct".into()], 0, 10).unwrap();
        assert_eq!((h[0]["cpu_pkg_src"].as_str(), h[0]["npu_busy_pct"].as_f64()), (Some("amdgpu-socket"), Some(3.0)));
        // healing is idempotent, and a healthy database takes the read-only fast path
        drop(s);
        assert_eq!(Store::open(&p).unwrap().count().unwrap(), 2);
        assert!(Store::open_readonly(&p).is_ok());
    }

    #[test]
    fn insert_names_its_columns_so_physical_order_does_not_matter() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("odd.db");
        write_partial_v3_fixture(&p).unwrap();
        {
            // a later partial build added the columns in a different order than a fresh database
            let c = Connection::open(&p).unwrap();
            c.execute("ALTER TABLE samples ADD COLUMN npu_mhz REAL", []).unwrap();
            c.execute("ALTER TABLE samples ADD COLUMN cpu_pkg_src TEXT", []).unwrap();
        }
        let mut s = Store::open(&p).unwrap();
        let mut sn = snap(2000, 5.0);
        sn.cpu.pkg_src = Some("zenpower".into());
        sn.npus = vec![crate::model::Npu { idx: 0, mhz: Some(900.0), ..Default::default() }];
        s.insert(&sn).unwrap();
        let h = s.history(1500, 3000, &["cpu_pkg_src".into(), "npu_mhz".into()], 0, 10).unwrap();
        assert_eq!((h[0]["cpu_pkg_src"].as_str(), h[0]["npu_mhz"].as_f64()), (Some("zenpower"), Some(900.0)));
    }

    #[test]
    fn migrates_v2_database_to_v3_keeping_old_rows() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("v2.db");
        {
            // exactly what a v2 build created: the v1 tables plus the v2 index, user_version 2
            let c = Connection::open(&p).unwrap();
            c.execute_batch(TABLES).unwrap();
            c.execute("INSERT INTO samples(ts,host,cpu_util_pct,est_total_w) VALUES(1000,'h',42.0,100.0)", []).unwrap();
            c.execute("INSERT INTO gpu_samples(ts,host,idx,name,power_w) VALUES(1000,'h',0,'G',100.0)", []).unwrap();
            c.pragma_update(None, "user_version", 2).unwrap();
        }
        assert!(Store::open_readonly(&p).is_err(), "a v2 database must be migrated by a writer first");
        let mut s = Store::open(&p).unwrap();
        assert_eq!(s.status().unwrap().schema_version, 3);
        // old rows are intact and the new columns read as NULL
        let rows =
            s.history(0, 2000, &["cpu_util_pct".into(), "nvme_temp_c".into(), "cpu_pkg_src".into()], 0, 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["cpu_util_pct"], 42.0);
        assert!(rows[0]["nvme_temp_c"].is_null() && rows[0]["cpu_pkg_src"].is_null());
        let g = s.gpu_history(0, 2000, None, 0, 10).unwrap();
        assert_eq!(g[0]["power_w"], 100.0);
        // and new rows can be written next to them
        let mut sn = snap(2000, 5.0);
        sn.nvme_temp_c = Some(41.0);
        s.insert(&sn).unwrap();
        assert_eq!(s.count().unwrap(), 2);
        // the migration is idempotent
        drop(s);
        Connection::open(&p).unwrap().pragma_update(None, "user_version", 2).unwrap();
        assert_eq!(Store::open(&p).unwrap().count().unwrap(), 2);
    }

    #[test]
    fn nvme_npu_and_package_source_roundtrip() {
        use crate::model::{Npu, Nvme, NvmeSensor};
        let d = tempfile::tempdir().unwrap();
        let mut s = Store::open(d.path().join("m.db")).unwrap();
        let mut sn = snap(1_000_000, 5.0);
        sn.cpu.pkg_src = Some("amdgpu-socket".into());
        sn.nvme = vec![Nvme {
            name: "nvme0".into(),
            model: Some("Test SSD".into()),
            composite_c: Some(41.0),
            sensors: vec![NvmeSensor { label: "Sensor 1".into(), temp_c: 43.0 }],
            source: "hwmon".into(),
        }];
        sn.nvme_temp_c = Some(41.0);
        sn.npus = vec![Npu {
            idx: 0,
            driver: "intel_vpu".into(),
            name: "NPU".into(),
            busy_pct: Some(12.5),
            mhz: Some(800.0),
            ..Default::default()
        }];
        sn.gpus[0].vendor = Some("amd".into());
        sn.gpus[0].integrated = Some(true);
        s.insert(&sn).unwrap();
        let h = s
            .history(
                0,
                2_000_000,
                &["nvme_temp_c".into(), "npu_busy_pct".into(), "npu_mhz".into(), "cpu_pkg_src".into()],
                0,
                10,
            )
            .unwrap();
        assert_eq!(h[0]["nvme_temp_c"], 41.0);
        assert_eq!(h[0]["npu_busy_pct"], 12.5);
        assert_eq!(h[0]["npu_mhz"], 800.0);
        assert_eq!(h[0]["cpu_pkg_src"], "amdgpu-socket");
        let n = s.nvme_history(0, 2_000_000, 0, 10).unwrap();
        assert_eq!((n[0]["name"].as_str(), n[0]["composite_c"].as_f64()), (Some("nvme0"), Some(41.0)));
        assert!(n[0]["sensors_json"].as_str().unwrap().contains("Sensor 1"));
        let nb = s.nvme_history(0, 2_000_000, 60, 10).unwrap();
        assert_eq!(nb[0]["composite_c"], 41.0);
        let p = s.npu_history(0, 2_000_000, 0, 10).unwrap();
        assert_eq!((p[0]["driver"].as_str(), p[0]["busy_pct"].as_f64()), (Some("intel_vpu"), Some(12.5)));
        assert_eq!(s.npu_history(0, 2_000_000, 60, 10).unwrap()[0]["mhz"], 800.0);
        // summaries include NVMe temperature; hosts without NVMe have no such metric
        let sm = s.summary(0, 2_000_000).unwrap();
        assert!(sm.metrics.iter().any(|m| m.field == "nvme_temp_c"));
        // pruning also clears the new tables
        s.prune(1, 1_000_000 + 10 * 86400).unwrap();
        assert!(s.nvme_history(0, 2_000_000, 0, 10).unwrap().is_empty());
        assert!(s.npu_history(0, 2_000_000, 0, 10).unwrap().is_empty());
    }

    #[test]
    fn hosts_without_the_new_sources_store_no_extra_rows() {
        let d = tempfile::tempdir().unwrap();
        let mut s = Store::open(d.path().join("m.db")).unwrap();
        s.insert(&snap(1_000_000, 5.0)).unwrap();
        assert!(s.nvme_history(0, 2_000_000, 0, 10).unwrap().is_empty());
        assert!(s.npu_history(0, 2_000_000, 0, 10).unwrap().is_empty());
        let h = s.history(0, 2_000_000, &["nvme_temp_c".into()], 0, 10).unwrap();
        assert!(h[0]["nvme_temp_c"].is_null());
    }

    #[test]
    fn refuses_a_newer_database() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("new.db");
        drop(Store::open(&p).unwrap());
        Connection::open(&p).unwrap().pragma_update(None, "user_version", SCHEMA_VERSION + 1).unwrap();
        let e = Store::open(&p).err().unwrap();
        assert!(e.to_string().contains("newer benchit-telemetry"), "{e}");
        assert!(Store::open_readonly(&p).is_err());
        // and it was left untouched
        let v: i64 = Connection::open(&p).unwrap().query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, SCHEMA_VERSION + 1);
    }

    #[test]
    fn wide_view_covers_four_gpus() {
        let d = tempfile::tempdir().unwrap();
        let mut s = Store::open(d.path().join("m.db")).unwrap();
        let mut sn = snap(1_000_000, 5.0);
        sn.gpus = (0..4)
            .map(|i| Gpu { idx: i, name: format!("G{i}"), power_w: Some(10.0 * (i + 1) as f64), ..Default::default() })
            .collect();
        s.insert(&sn).unwrap();
        let mut buf = Vec::new();
        s.export_csv(0, 2_000_000, &mut buf).unwrap();
        let text = String::from_utf8(buf).unwrap();
        let header = text.lines().next().unwrap();
        assert!(header.contains("gpu3_power_w"), "{header}");
        assert!(text.lines().nth(1).unwrap().contains(",40,"), "gpu3 power present");
    }

    #[test]
    fn csv_cells_are_not_formulas() {
        assert_eq!(csv_escape("=HYPERLINK(\"x\")"), "\"'=HYPERLINK(\"\"x\"\")\"");
        assert_eq!(csv_escape("+1"), "'+1");
        assert_eq!(csv_escape("@SUM(A1)"), "'@SUM(A1)");
        assert_eq!(csv_escape("a\rb"), "\"a\rb\"");
        assert_eq!(csv_escape("plain"), "plain");
        assert_eq!(csv_escape("a,b"), "\"a,b\"");
    }

    #[test]
    fn csv_export() {
        let d = tempfile::tempdir().unwrap();
        let mut s = Store::open(d.path().join("m.db")).unwrap();
        s.insert(&snap(1_000_000, 5.0)).unwrap();
        let mut buf = Vec::new();
        assert_eq!(s.export_csv(0, 2_000_000, &mut buf).unwrap(), 1);
        let text = String::from_utf8(buf).unwrap();
        assert!(text.starts_with("local_time,ts,host,"));
        assert!(text.contains("\"[{\"\"name\"\":\"\"cpu\"\",\"\"rpm\"\":900}]\""));
    }
    #[test]
    fn json_export_and_export_to_dir() {
        let d = tempfile::tempdir().unwrap();
        let mut s = Store::open(d.path().join("m.db")).unwrap();
        s.insert(&snap(1_000_000, 5.0)).unwrap();
        let mut buf = Vec::new();
        assert_eq!(s.export_json(0, 2_000_000, &mut buf).unwrap(), 1);
        let v: serde_json::Value = serde_json::from_slice(&buf).unwrap();
        let arr = v.as_array().expect("json array");
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["ts"], 1_000_000);
        assert_eq!(arr[0]["host"], "test");

        let path = export_to_dir(&s, d.path(), 0, 2_000_000, "1h", crate::prefs::ExportKind::Csv, 0).unwrap();
        assert_eq!(path.file_name().unwrap(), "telemetry-1h-19700101T000000Z.csv");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("local_time,ts,host,"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions();
            assert_eq!(mode.mode() & 0o777, 0o600);
        }

        let path = export_to_dir(&s, d.path(), 0, 2_000_000, "24h", crate::prefs::ExportKind::Json, 0).unwrap();
        assert_eq!(path.extension().unwrap(), "json");
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v.as_array().unwrap().len(), 1);
    }

    #[test]
    fn closing_a_mark_by_name_succeeds_only_once() {
        let d = tempfile::tempdir().unwrap();
        let s = Store::open(d.path().join("m.db")).unwrap();
        let id = s.mark_start("h", "race", 100.0, None).unwrap();
        // two connections, as two clients would have
        let other = Store::open(d.path().join("m.db")).unwrap();
        assert_eq!(s.mark_end(Some("h"), "race", 200.0, Some(0)).unwrap(), Some(id));
        assert_eq!(other.mark_end(Some("h"), "race", 300.0, Some(1)).unwrap(), None, "already closed");
        let m = s.mark_by_id(id).unwrap().unwrap();
        assert_eq!((m.t_end, m.exit_code), (Some(200.0), Some(0)), "the first close stands");
    }

    #[test]
    fn device_count_counts_distinct_devices() {
        let d = tempfile::tempdir().unwrap();
        let mut s = Store::open(d.path().join("m.db")).unwrap();
        let mut a = snap(1_000_000, 5.0);
        a.gpus.push(Gpu { idx: 1, name: "GPU B".into(), ..Default::default() });
        s.insert(&a).unwrap();
        s.insert(&snap(1_000_010, 5.0)).unwrap();
        assert_eq!(s.device_count(DeviceTable::Gpu, 0, 2_000_000, None).unwrap(), 2);
        assert_eq!(s.device_count(DeviceTable::Gpu, 0, 2_000_000, Some(1)).unwrap(), 1);
        assert_eq!(s.device_count(DeviceTable::Gpu, 1_000_005, 2_000_000, None).unwrap(), 1);
        assert_eq!(s.device_count(DeviceTable::Nvme, 0, 2_000_000, None).unwrap(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn new_database_is_private_from_the_start() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("sub/dir/m.db");
        drop(Store::open(&p).unwrap());
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(d.path().join("sub/dir")).unwrap().permissions().mode() & 0o777, 0o700);
    }

    #[test]
    fn json_export_streams_valid_json_for_zero_and_many_rows() {
        let d = tempfile::tempdir().unwrap();
        let mut s = Store::open(d.path().join("m.db")).unwrap();
        let mut buf = Vec::new();
        assert_eq!(s.export_json(0, 2_000_000, &mut buf).unwrap(), 0);
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&buf).unwrap(), serde_json::json!([]));
        for i in 0..3 {
            s.insert(&snap(1_000_000 + i * 10, 5.0)).unwrap();
        }
        buf.clear();
        assert_eq!(s.export_json(0, 2_000_000, &mut buf).unwrap(), 3);
        let v: serde_json::Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(v.as_array().unwrap().len(), 3);
        assert_eq!(v[2]["ts"], 1_000_020);
    }

    #[cfg(unix)]
    #[test]
    fn export_to_dir_never_overwrites_or_follows_links() {
        let d = tempfile::tempdir().unwrap();
        let s = Store::open(d.path().join("m.db")).unwrap();
        let exports = d.path().join(crate::paths::EXPORTS_DIR);
        std::fs::create_dir_all(&exports).unwrap();
        let victim = d.path().join("victim.txt");
        std::fs::write(&victim, "keep").unwrap();
        std::os::unix::fs::symlink(&victim, exports.join("telemetry-1h-19700101T000000Z.csv")).unwrap();
        let p = export_to_dir(&s, d.path(), 0, 1, "1h", crate::prefs::ExportKind::Csv, 0).unwrap();
        assert_eq!(p.file_name().unwrap(), "telemetry-1h-19700101T000000Z-2.csv");
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
    }
}
