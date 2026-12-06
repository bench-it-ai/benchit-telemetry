//! Energy use and cost from the stored power samples, and a short forecast.
//!
//! Power is `est_total_w`: CPU package power plus discrete GPU board power (see the `Snapshot`
//! docs). It is not wall power; memory, fans, drives and the display are not counted.
//!
//! Energy is the trapezoid integral of the samples. A span between two samples longer than
//! three sample intervals is a gap and is skipped, never interpolated, so a window with gaps
//! reports less energy and a lower coverage, not a guess.
use serde::Serialize;

/// Cost per kWh used until the user sets one.
pub const DEFAULT_COST_PER_KWH: f64 = 0.60;
/// Largest accepted cost per kWh. A typo guard, not a tariff limit.
pub const MAX_COST_PER_KWH: f64 = 100.0;
/// `meta` key holding the cost per kWh.
pub const COST_META_KEY: &str = "cost_per_kwh";
/// Reporting windows: label and length in seconds.
pub const WINDOWS: [(&str, i64); 3] = [("24h", 86_400), ("7d", 7 * 86_400), ("30d", 30 * 86_400)];

const HOUR: i64 = 3_600;
const DAY: i64 = 86_400;
/// Days of history the hourly profile looks back over.
const PROFILE_DAYS: i64 = 7;
/// Window of the "recent average" the profile is blended with.
const RECENT_S: i64 = 6 * HOUR;
/// Share of the profile in the blend; the recent average gets the rest.
const PROFILE_WEIGHT: f64 = 0.7;
/// A past hour needs this share of its seconds covered to count toward the profile.
const MIN_SLOT_COVERAGE: f64 = 0.5;
/// Least covered seconds for the recent and long averages to count.
const MIN_AVG_COVERAGE_S: i64 = 1_800;
/// The hourly profile is used only with at least this much history (a day, less an hour of slack).
const PROFILE_MIN_HISTORY_S: i64 = DAY - HOUR;
/// A window whose first sample is later than this after its start is reported as partial.
/// Retention prunes hourly, so a full-retention window can start up to an hour late.
const PARTIAL_TOLERANCE_S: i64 = HOUR;

/// Check a cost per kWh: finite, not negative, at most [`MAX_COST_PER_KWH`]. Rounded to 4 places.
pub fn validate_cost(v: f64) -> Result<f64, String> {
    if !v.is_finite() || !(0.0..=MAX_COST_PER_KWH).contains(&v) {
        return Err(format!("cost_per_kwh must be a number from 0 to {MAX_COST_PER_KWH}"));
    }
    Ok((v * 10_000.0).round() / 10_000.0)
}

/// Parse a stored cost; anything unusable is the default.
pub fn parse_cost(stored: Option<&str>) -> f64 {
    stored
        .and_then(|s| s.trim().parse::<f64>().ok())
        .and_then(|v| validate_cost(v).ok())
        .unwrap_or(DEFAULT_COST_PER_KWH)
}

/// Power samples `(unix seconds, watts)`, oldest first, plus the longest span treated as continuous.
#[derive(Debug, Clone)]
pub struct PowerSeries {
    pts: Vec<(i64, f64)>,
    max_gap: i64,
}

/// Energy over part of a series.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Span {
    /// Watt-hours; `None` when no two samples were close enough to integrate.
    pub wh: Option<f64>,
    /// Seconds the integral covers.
    pub covered_s: i64,
    /// Samples inside the span.
    pub samples: usize,
    /// Timestamp of the first sample inside the span.
    pub first_ts: Option<i64>,
}

impl PowerSeries {
    /// `pts` must be sorted by time. `max_gap` is the longest span (seconds) bridged by one segment.
    pub fn new(pts: Vec<(i64, f64)>, max_gap: i64) -> Self {
        Self { pts, max_gap }
    }

    /// Integrate the samples with `from <= ts <= to`. Only spans with both ends inside count.
    pub fn span(&self, from: i64, to: i64) -> Span {
        let lo = self.pts.partition_point(|p| p.0 < from);
        let hi = self.pts.partition_point(|p| p.0 <= to);
        let s = &self.pts[lo..hi];
        let (wh, covered_s) = crate::store::integrate(s, self.max_gap);
        Span { wh, covered_s, samples: s.len(), first_ts: s.first().map(|p| p.0) }
    }

    /// Average watts over the covered part of `[from, to]`, if at least `min_cov` seconds are covered.
    fn avg_w(&self, from: i64, to: i64, min_cov: i64) -> Option<f64> {
        let sp = self.span(from, to);
        match sp.wh {
            Some(wh) if sp.covered_s >= min_cov.max(1) => Some(wh * 3600.0 / sp.covered_s as f64),
            _ => None,
        }
    }
}

/// Energy and cost over one trailing window.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct WindowEnergy {
    pub label: String,
    pub from: i64,
    pub to: i64,
    pub window_s: i64,
    pub samples: usize,
    /// Kilowatt-hours used; `None` with no usable samples.
    pub kwh: Option<f64>,
    /// `kwh` times the cost per kWh.
    pub cost: Option<f64>,
    /// Average watts over the covered time.
    pub avg_w: Option<f64>,
    pub covered_s: i64,
    /// Share of the window the integral covers, 0 to 100.
    pub coverage_pct: f64,
    /// Timestamp of the first stored sample in the window.
    pub data_from: Option<i64>,
    /// True when the data starts later than the window does (a new install, or retention).
    pub partial: bool,
    /// Plain-text reason when the window is not fully covered.
    pub note: Option<String>,
}

/// One hour of the forecast.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ForecastHour {
    /// Start of this forecast hour (unix seconds): `now + k * 3600` for the k-th hour, so hours
    /// are counted from `now`, not aligned to the clock.
    pub ts: i64,
    pub w: f64,
    pub kwh: f64,
    /// True when the hour uses the hourly profile, false when it falls back to an average.
    pub from_profile: bool,
}

/// Forecast for the next 24 hours.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Forecast {
    pub from: i64,
    pub to: i64,
    pub kwh: Option<f64>,
    pub cost: Option<f64>,
    /// `hourly_profile`, `recent_average`, `long_average` or `none`.
    pub kind: String,
    /// One plain line naming the method.
    pub method: String,
    /// Most days of history any hour was based on.
    pub profile_days: usize,
    /// Average watts over the last 6 hours, when there is enough data.
    pub recent_w: Option<f64>,
    pub hours: Vec<ForecastHour>,
    /// Set when the forecast rests on thin history.
    pub note: Option<String>,
}

/// Everything the `/energy` endpoint and the panel show.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct EnergyReport {
    pub now: i64,
    pub cost_per_kwh: f64,
    pub default_cost_per_kwh: f64,
    /// What the power figure measures.
    pub basis: String,
    pub windows: Vec<WindowEnergy>,
    pub forecast: Forecast,
}

fn pct(covered: i64, total: i64) -> f64 {
    if total <= 0 {
        return 0.0;
    }
    (1000.0 * covered as f64 / total as f64).round().min(1000.0) / 10.0
}

/// "3.2 days", "5.5 hours", "40 minutes".
pub fn age_text(secs: i64) -> String {
    let s = secs.max(0) as f64;
    if s >= 2.0 * DAY as f64 {
        format!("{:.1} days", s / DAY as f64)
    } else if s >= 2.0 * HOUR as f64 {
        format!("{:.1} hours", s / HOUR as f64)
    } else {
        format!("{} minutes", (s / 60.0).round() as i64)
    }
}

/// Energy and cost over `[now - window_s, now]`. `retain_days` names the retention in the note
/// when the window is at least that long.
pub fn window_energy(
    series: &PowerSeries,
    label: &str,
    window_s: i64,
    now: i64,
    cost: f64,
    retain_days: Option<u32>,
) -> WindowEnergy {
    let from = now - window_s;
    let sp = series.span(from, now);
    let kwh = sp.wh.map(|w| w / 1000.0);
    let avg_w = sp.wh.filter(|_| sp.covered_s > 0).map(|wh| wh * 3600.0 / sp.covered_s as f64);
    let partial = sp.first_ts.is_none_or(|f| f > from + PARTIAL_TOLERANCE_S.max(2 * series.max_gap));
    let mut parts: Vec<String> = Vec::new();
    match sp.first_ts {
        None => parts.push("no power samples in this window".into()),
        Some(first) => {
            if partial {
                let mut s = format!("data covers only the last {}", age_text(now - first));
                if retain_days.is_some_and(|d| window_s >= i64::from(d) * DAY) {
                    s.push_str(&format!(" (retention keeps {} days)", retain_days.unwrap_or(0)));
                }
                parts.push(s);
            }
            let span_s = now - first;
            let in_span = pct(sp.covered_s, span_s);
            if span_s > 0 && in_span < 95.0 {
                parts.push(format!("gaps: {:.0}% of the recorded span has no usable samples", 100.0 - in_span));
            }
        }
    }
    WindowEnergy {
        label: label.to_string(),
        from,
        to: now,
        window_s,
        samples: sp.samples,
        kwh,
        cost: kwh.map(|k| k * cost),
        avg_w,
        covered_s: sp.covered_s,
        coverage_pct: pct(sp.covered_s, window_s),
        data_from: sp.first_ts,
        partial,
        note: (!parts.is_empty()).then(|| parts.join("; ")),
    }
}

/// Forecast the 24 hours after `now`.
///
/// For each of the 24 hours, average the same hour on each of the last 7 days (hours with at
/// least half their time covered), then blend 70% of that with 30% of the last 6 hours' average.
/// With under a day of history the profile is skipped.
/// An hour with no history uses the 6 hour average, and with no recent data either, the average
/// over everything in the last 7 days.
pub fn forecast(series: &PowerSeries, now: i64, cost: f64) -> Forecast {
    let recent = series.avg_w(now - RECENT_S, now, MIN_AVG_COVERAGE_S);
    let long = series.avg_w(now - PROFILE_DAYS * DAY, now, MIN_AVG_COVERAGE_S);
    let history_s = series.span(now - PROFILE_DAYS * DAY, now).first_ts.map_or(0, |f| now - f);
    let use_profile = history_s >= PROFILE_MIN_HISTORY_S;
    let mut hours = Vec::with_capacity(24);
    let mut max_days = 0usize;
    let mut missing = false;
    for k in 0..24 {
        let start = now + k * HOUR;
        let days: Vec<f64> = (1..=PROFILE_DAYS)
            .filter(|_| use_profile)
            .filter_map(|d| {
                let s = start - d * DAY;
                series.avg_w(s, s + HOUR, (MIN_SLOT_COVERAGE * HOUR as f64) as i64)
            })
            .collect();
        max_days = max_days.max(days.len());
        let profile = (!days.is_empty()).then(|| days.iter().sum::<f64>() / days.len() as f64);
        let (w, from_profile) = match (profile, recent, long) {
            (Some(p), Some(r), _) => (Some(PROFILE_WEIGHT * p + (1.0 - PROFILE_WEIGHT) * r), true),
            (Some(p), None, _) => (Some(p), true),
            (None, Some(r), _) => (Some(r), false),
            (None, None, l) => (l, false),
        };
        match w {
            Some(w) => hours.push(ForecastHour { ts: start, w, kwh: w / 1000.0, from_profile }),
            None => missing = true,
        }
    }
    let base = Forecast {
        from: now,
        to: now + 24 * HOUR,
        kwh: None,
        cost: None,
        kind: "none".into(),
        method: "Not enough power data to forecast.".into(),
        profile_days: 0,
        recent_w: recent,
        hours: Vec::new(),
        note: None,
    };
    if missing || hours.is_empty() {
        return base;
    }
    let profile_hours = hours.iter().filter(|h| h.from_profile).count();
    let kwh: f64 = hours.iter().map(|h| h.kwh).sum();
    let (kind, method) = if profile_hours == 0 {
        if recent.is_some() {
            ("recent_average", "Last 6h average held flat; under a day of history.".to_string())
        } else {
            ("long_average", "Average of the recorded history held flat; too little recent data.".to_string())
        }
    } else {
        let blend = if recent.is_some() { " (70%) + last 6h average (30%)" } else { "" };
        let fallback = if recent.is_some() { "6h" } else { "7d" };
        let tail =
            if profile_hours < 24 { format!("; no-history hours use the {fallback} average") } else { String::new() };
        let unit = if max_days == 1 { "day" } else { "days" };
        ("hourly_profile", format!("Hourly profile of last {max_days} {unit}{blend}{tail}."))
    };
    let note = (max_days < 3).then(|| "low confidence: under 3 days of history".to_string());
    Forecast {
        kwh: Some(kwh),
        cost: Some(kwh * cost),
        kind: kind.into(),
        method,
        profile_days: max_days,
        hours,
        note,
        ..base
    }
}

/// The three windows and the forecast, ending at `now`.
pub fn report(series: &PowerSeries, now: i64, cost: f64, retain_days: Option<u32>) -> EnergyReport {
    EnergyReport {
        now,
        cost_per_kwh: cost,
        default_cost_per_kwh: DEFAULT_COST_PER_KWH,
        basis: "CPU package plus discrete GPU power (est_total_w), not wall power".into(),
        windows: WINDOWS.iter().map(|(l, s)| window_energy(series, l, *s, now, cost, retain_days)).collect(),
        forecast: forecast(series, now, cost),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Samples every `step` seconds from `from` to `to` inclusive, `w(ts)` watts each.
    fn series(from: i64, to: i64, step: i64, w: impl Fn(i64) -> f64) -> Vec<(i64, f64)> {
        (0..=(to - from) / step).map(|i| from + i * step).map(|t| (t, w(t))).collect()
    }

    fn near(a: f64, b: f64, tol: f64) {
        assert!((a - b).abs() <= tol, "{a} vs {b} (tol {tol})");
    }

    #[test]
    fn constant_power_for_an_hour() {
        let s = PowerSeries::new(series(0, 3600, 10, |_| 100.0), 30);
        let sp = s.span(0, 3600);
        assert_eq!((sp.covered_s, sp.samples, sp.first_ts), (3600, 361, Some(0)));
        near(sp.wh.unwrap(), 100.0, 1e-9);
    }

    #[test]
    fn ramp_uses_the_trapezoid() {
        // 0 W rising to 100 W over an hour averages 50 W: 50 Wh.
        let s = PowerSeries::new(series(0, 3600, 10, |t| t as f64 / 36.0), 30);
        near(s.span(0, 3600).wh.unwrap(), 50.0, 1e-9);
    }

    #[test]
    fn long_gaps_are_skipped_not_interpolated() {
        // 10 min at 100 W, an hour with no samples, then 10 min at 100 W.
        let mut pts = series(0, 600, 10, |_| 100.0);
        pts.extend(series(4200, 4800, 10, |_| 100.0));
        let s = PowerSeries::new(pts, 30);
        let sp = s.span(0, 4800);
        assert_eq!(sp.covered_s, 1200);
        near(sp.wh.unwrap(), 100.0 * 1200.0 / 3600.0, 1e-9);
        // a span of exactly three intervals is still continuous, one second more is a gap
        assert_eq!(PowerSeries::new(vec![(0, 10.0), (30, 10.0)], 30).span(0, 30).covered_s, 30);
        assert_eq!(PowerSeries::new(vec![(0, 10.0), (31, 10.0)], 30).span(0, 31).covered_s, 0);
    }

    #[test]
    fn samples_outside_the_window_are_ignored() {
        let s = PowerSeries::new(series(0, 7200, 10, |t| if t < 3600 { 1000.0 } else { 100.0 }), 30);
        let sp = s.span(3600, 7200);
        assert_eq!(sp.covered_s, 3600);
        near(sp.wh.unwrap(), 100.0, 1e-9);
        assert_eq!(s.span(8000, 9000).wh, None);
    }

    #[test]
    fn window_energy_costs_and_covers() {
        let now = 10 * DAY;
        let s = PowerSeries::new(series(now - DAY, now, 10, |_| 200.0), 30);
        let w = window_energy(&s, "24h", DAY, now, 0.60, Some(30));
        near(w.kwh.unwrap(), 4.8, 1e-9);
        near(w.cost.unwrap(), 2.88, 1e-9);
        near(w.avg_w.unwrap(), 200.0, 1e-9);
        assert_eq!((w.coverage_pct, w.partial, w.note), (100.0, false, None));
        // the same data in a 7d window is partial and says so
        let w = window_energy(&s, "7d", 7 * DAY, now, 0.60, Some(30));
        near(w.kwh.unwrap(), 4.8, 1e-9);
        assert!(w.partial);
        assert_eq!(w.coverage_pct, 14.3);
        assert_eq!(w.note.as_deref(), Some("data covers only the last 24.0 hours"));
    }

    #[test]
    fn thirty_day_window_names_retention() {
        let now = 40 * DAY;
        let s = PowerSeries::new(series(now - 12 * 3600, now, 10, |_| 100.0), 30);
        let w = window_energy(&s, "30d", 30 * DAY, now, 0.5, Some(30));
        assert!(w.partial);
        assert_eq!(w.note.as_deref(), Some("data covers only the last 12.0 hours (retention keeps 30 days)"));
        // full retention that starts a few minutes late is not reported as partial
        let s = PowerSeries::new(series(now - 30 * DAY + 600, now, 60, |_| 100.0), 180);
        let w = window_energy(&s, "30d", 30 * DAY, now, 0.5, Some(30));
        assert!(!w.partial, "{:?}", w.note);
    }

    #[test]
    fn gaps_lower_coverage_and_are_reported() {
        let now = DAY;
        let mut pts = series(0, 12 * 3600, 10, |_| 100.0);
        pts.extend(series(18 * 3600, now, 10, |_| 100.0));
        let w = window_energy(&PowerSeries::new(pts, 30), "24h", DAY, now, 0.6, None);
        assert_eq!(w.coverage_pct, 75.0);
        assert!(!w.partial);
        assert_eq!(w.note.as_deref(), Some("gaps: 25% of the recorded span has no usable samples"));
        near(w.kwh.unwrap(), 18.0 * 0.1, 1e-9);
    }

    #[test]
    fn empty_window_has_no_figures() {
        let w = window_energy(&PowerSeries::new(Vec::new(), 30), "24h", DAY, DAY, 0.6, None);
        assert_eq!((w.kwh, w.cost, w.avg_w, w.coverage_pct, w.samples), (None, None, None, 0.0, 0));
        assert!(w.partial);
        assert_eq!(w.note.as_deref(), Some("no power samples in this window"));
    }

    #[test]
    fn cost_validation() {
        assert_eq!(validate_cost(0.6), Ok(0.6));
        assert_eq!(validate_cost(0.0), Ok(0.0));
        assert_eq!(validate_cost(0.123456), Ok(0.1235));
        for bad in [-0.01, f64::NAN, f64::INFINITY, 100.01] {
            assert!(validate_cost(bad).is_err(), "{bad}");
        }
        assert_eq!(parse_cost(None), 0.60);
        assert_eq!(parse_cost(Some("0.25")), 0.25);
        assert_eq!(parse_cost(Some("junk")), 0.60);
        assert_eq!(parse_cost(Some("-3")), 0.60);
    }

    /// 8 days of 50 W overnight and 100 W from 08:00 to 20:00, ending at 10:00 on day 8.
    fn daily_pattern() -> (PowerSeries, i64) {
        let now = 8 * DAY + 10 * HOUR;
        let pts = series(0, now, 10, |t| if (8 * HOUR..20 * HOUR).contains(&(t % DAY)) { 100.0 } else { 50.0 });
        (PowerSeries::new(pts, 30), now)
    }

    #[test]
    fn forecast_follows_the_hourly_profile() {
        let (s, now) = daily_pattern();
        let f = forecast(&s, now, 0.60);
        assert_eq!(f.kind, "hourly_profile");
        assert_eq!(f.hours.len(), 24);
        assert_eq!((f.from, f.to), (now, now + DAY));
        assert!(f.hours.iter().all(|h| h.from_profile));
        assert_eq!(f.profile_days, 7);
        assert_eq!(f.method, "Hourly profile of last 7 days (70%) + last 6h average (30%).");
        assert_eq!(f.note, None);
        // recent: 04:00 to 10:00 is 4 h at 50 W and 2 h at 100 W
        near(f.recent_w.unwrap(), (4.0 * 50.0 + 2.0 * 100.0) / 6.0, 0.5);
        // 70% of the profile (12 h at 100 W, 12 h at 50 W) plus 30% of the recent average
        let want = 0.7 * (12.0 * 100.0 + 12.0 * 50.0) / 1000.0 + 0.3 * f.recent_w.unwrap() * 24.0 / 1000.0;
        near(f.kwh.unwrap(), want, 0.02);
        near(f.cost.unwrap(), f.kwh.unwrap() * 0.60, 1e-9);
        near(f.hours.iter().map(|h| h.kwh).sum::<f64>(), f.kwh.unwrap(), 1e-9);
        // 12:00 is a daytime hour and 02:00 an overnight one
        let at = |hod: i64| f.hours.iter().find(|h| (h.ts % DAY) / HOUR == hod).unwrap().w;
        assert!(at(12) > at(2) + 20.0, "{} vs {}", at(12), at(2));
        for (i, h) in f.hours.iter().enumerate() {
            assert_eq!(h.ts, now + i as i64 * HOUR);
        }
    }

    #[test]
    fn forecast_with_under_a_day_uses_the_recent_average() {
        let now = 5 * DAY;
        let s = PowerSeries::new(series(now - 2 * HOUR, now, 10, |_| 80.0), 30);
        let f = forecast(&s, now, 0.5);
        assert_eq!(f.kind, "recent_average");
        assert_eq!(f.profile_days, 0);
        near(f.kwh.unwrap(), 80.0 * 24.0 / 1000.0, 1e-9);
        near(f.cost.unwrap(), 0.96, 1e-9);
        assert!(f.hours.iter().all(|h| !h.from_profile));
        assert_eq!(f.note.as_deref(), Some("low confidence: under 3 days of history"));
    }

    #[test]
    fn forecast_with_scattered_old_data_uses_the_long_average() {
        let now = 20 * DAY;
        // three 15 minute blocks at 60 W, days ago and at different hours: each is under half an
        // hour, so none feeds the profile, but together they clear the long-average minimum
        let mut pts = Vec::new();
        for d in (3..6).rev() {
            pts.extend(series(now - d * DAY + d * HOUR, now - d * DAY + d * HOUR + 900, 10, |_| 60.0));
        }
        let f = forecast(&PowerSeries::new(pts, 30), now, 0.6);
        assert_eq!(f.kind, "long_average");
        near(f.kwh.unwrap(), 60.0 * 24.0 / 1000.0, 1e-9);
        assert!(f.hours.iter().all(|h| !h.from_profile));
    }

    #[test]
    fn one_old_hour_feeds_only_its_own_slot() {
        let now = 20 * DAY;
        // an hour at 60 W three days ago: it is the same hour of day as one forecast slot only
        let s = PowerSeries::new(series(now - 3 * DAY - 7 * HOUR, now - 3 * DAY - 6 * HOUR, 10, |_| 60.0), 30);
        let f = forecast(&s, now, 0.6);
        assert_eq!(f.kind, "hourly_profile");
        assert_eq!(f.hours.iter().filter(|h| h.from_profile).count(), 1);
        assert_eq!(f.method, "Hourly profile of last 1 day; no-history hours use the 7d average.");
    }

    #[test]
    fn forecast_with_no_data_says_so() {
        let f = forecast(&PowerSeries::new(Vec::new(), 30), DAY, 0.6);
        assert_eq!((f.kind.as_str(), f.kwh, f.cost), ("none", None, None));
        assert!(f.hours.is_empty());
        assert_eq!(f.method, "Not enough power data to forecast.");
        // under half an hour of data is not enough either
        let f = forecast(&PowerSeries::new(series(0, 600, 10, |_| 50.0), 30), 700, 0.6);
        assert_eq!(f.kind, "none");
    }

    #[test]
    fn hours_without_history_fall_back_to_the_recent_average() {
        // two days of data, but only the first day covers the evening hours the forecast needs
        let now = 2 * DAY + 10 * HOUR;
        let mut pts = series(DAY + 8 * HOUR, DAY + 10 * HOUR, 10, |_| 100.0);
        pts.extend(series(2 * DAY + 4 * HOUR, now, 10, |_| 40.0));
        let f = forecast(&PowerSeries::new(pts, 30), now, 0.6);
        assert_eq!(f.kind, "hourly_profile");
        let (p, q): (Vec<_>, Vec<_>) = f.hours.iter().partition(|h| h.from_profile);
        assert!(!p.is_empty() && !q.is_empty());
        assert!(q.iter().all(|h| (h.w - 40.0).abs() < 1e-9));
        assert!(f.method.ends_with("no-history hours use the 6h average."), "{}", f.method);
    }

    #[test]
    fn report_has_three_windows_in_order() {
        let (s, now) = daily_pattern();
        let r = report(&s, now, 0.6, Some(30));
        let labels: Vec<_> = r.windows.iter().map(|w| w.label.as_str()).collect();
        assert_eq!(labels, ["24h", "7d", "30d"]);
        assert_eq!(r.cost_per_kwh, 0.6);
        assert!(r.windows[0].kwh.unwrap() < r.windows[1].kwh.unwrap());
        // 8 days of data: the 7d window is full, the 30d window is partial
        assert!(!r.windows[1].partial && r.windows[2].partial);
        assert_eq!(r.windows[2].note.as_deref(), Some("data covers only the last 8.4 days (retention keeps 30 days)"));
    }

    #[test]
    fn age_text_units() {
        assert_eq!(age_text(90), "2 minutes");
        assert_eq!(age_text(3 * HOUR), "3.0 hours");
        assert_eq!(age_text(3 * DAY), "3.0 days");
    }
}
