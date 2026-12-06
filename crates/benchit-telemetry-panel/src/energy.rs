//! Energy figures for the panel: a background refresh from the history database, and saving
//! the cost per kWh. The panel never computes energy on the UI thread; the 30 day query reads
//! a few hundred thousand rows.
use benchit_telemetry_core::energy::{validate_cost, EnergyReport, DEFAULT_COST_PER_KWH};
use benchit_telemetry_core::{paths, timefmt, Store};
use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// How often the figures are recomputed.
pub const REFRESH: Duration = Duration::from_secs(120);

/// Latest report plus the worker that is computing the next one.
#[derive(Default)]
pub struct Energy {
    pub report: Option<EnergyReport>,
    rx: Option<mpsc::Receiver<Result<EnergyReport, String>>>,
    last: Option<Instant>,
}

impl Energy {
    /// Cost per kWh to show: the saved one, or the default before the first report.
    pub fn cost(&self) -> f64 {
        self.report.as_ref().map_or(DEFAULT_COST_PER_KWH, |r| r.cost_per_kwh)
    }

    /// Take a finished report, if the worker has one.
    pub fn poll(&mut self) -> Option<String> {
        let rx = self.rx.as_ref()?;
        match rx.try_recv() {
            Ok(Ok(r)) => {
                self.report = Some(r);
                self.rx = None;
            }
            Ok(Err(e)) => {
                self.rx = None;
                return Some(e);
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => self.rx = None,
        }
        None
    }

    /// Whether a new computation should start now.
    pub fn due(&self) -> bool {
        self.rx.is_none() && self.last.is_none_or(|t| t.elapsed() >= REFRESH)
    }

    /// Start computing in the background; `wake` runs when the result is ready.
    pub fn start(&mut self, dir: &Path, wake: impl FnOnce() + Send + 'static) {
        if self.rx.is_some() {
            return;
        }
        self.last = Some(Instant::now());
        let (tx, rx) = mpsc::channel();
        let dir = dir.to_path_buf();
        std::thread::spawn(move || {
            let _ = tx.send(load(&dir).map_err(|e| format!("{e:#}")));
            wake();
        });
        self.rx = Some(rx);
    }

    /// Compute now, on this thread (for the one-frame `--snapshot`).
    pub fn load_now(&mut self, dir: &Path) {
        self.report = load(dir).ok();
        self.last = Some(Instant::now());
    }

    /// Recompute at the next tick (after the cost changed).
    pub fn invalidate(&mut self) {
        self.last = None;
    }
}

/// Energy report from the database in `dir`.
pub fn load(dir: &Path) -> anyhow::Result<EnergyReport> {
    Store::open_readonly(dir.join(paths::DB_FILE))?.energy_report(timefmt::now())
}

/// A typed cost: optional `$`, then a number.
pub fn parse_cost(text: &str) -> Result<f64, String> {
    let t = text.trim().trim_start_matches('$').trim();
    let v: f64 = t.parse().map_err(|_| "enter a number, like 0.60".to_string())?;
    validate_cost(v)
}

/// Validate `text` and save it as the cost per kWh in the database in `dir`. The database must
/// exist: the daemon creates it, the panel does not.
pub fn save_cost(dir: &Path, text: &str) -> Result<f64, String> {
    let v = parse_cost(text)?;
    let db = dir.join(paths::DB_FILE);
    if !db.exists() {
        return Err("no database yet; start the daemon first".into());
    }
    Store::open(&db).and_then(|s| s.set_cost_per_kwh(v)).map_err(|e| format!("{e:#}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_costs() {
        assert_eq!(parse_cost("0.45"), Ok(0.45));
        assert_eq!(parse_cost(" $0.3 "), Ok(0.3));
        assert_eq!(parse_cost("1"), Ok(1.0));
        assert!(parse_cost("").is_err() && parse_cost("abc").is_err() && parse_cost("0,5").is_err());
        assert!(parse_cost("-1").is_err() && parse_cost("NaN").is_err() && parse_cost("101").is_err());
    }

    #[test]
    fn saving_needs_a_database_and_a_valid_number() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(save_cost(d.path(), "0.5").unwrap_err(), "no database yet; start the daemon first");
        assert!(!d.path().join(paths::DB_FILE).exists(), "the panel must not create the database");
        drop(Store::open(d.path().join(paths::DB_FILE)).unwrap());
        assert!(save_cost(d.path(), "nope").is_err());
        assert_eq!(save_cost(d.path(), "$0.42").unwrap(), 0.42);
        let s = Store::open_readonly(d.path().join(paths::DB_FILE)).unwrap();
        assert_eq!(s.cost_per_kwh().unwrap(), 0.42);
    }

    #[test]
    fn refresh_runs_off_the_ui_thread_and_picks_up_the_saved_cost() {
        let d = tempfile::tempdir().unwrap();
        drop(Store::open(d.path().join(paths::DB_FILE)).unwrap());
        save_cost(d.path(), "0.25").unwrap();
        let mut e = Energy::default();
        assert!(e.due() && e.cost() == 0.60);
        e.start(d.path(), || {});
        assert!(!e.due(), "one computation at a time");
        for _ in 0..200 {
            if e.report.is_some() {
                break;
            }
            assert_eq!(e.poll(), None);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(e.cost(), 0.25);
        assert!(!e.due(), "fresh figures are not recomputed at once");
        e.invalidate();
        assert!(e.due());
    }

    #[test]
    fn a_missing_database_is_an_error_not_a_panic() {
        let mut e = Energy::default();
        e.start(Path::new("/nonexistent/benchit"), || {});
        let mut err = None;
        for _ in 0..200 {
            err = e.poll();
            if err.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(err.is_some() && e.report.is_none());
    }
}
