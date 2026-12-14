//! Species diversity queries: richness, Shannon entropy, and evenness over time.
//!
//! "Species richness" counts how many distinct species were observed.
//! "Shannon diversity" (H′) measures both richness and evenness:
//!   H′ = -Σ(pᵢ · ln pᵢ)  where pᵢ = detections of species i / total detections
//!
//! Higher H′ → more balanced community. Useful for comparing seasonal windows.

use super::QueryPlan;

/// The days a richness or diversity row is reported for, judged by effort.
///
/// A row for every date of the window from the station's first detection to
/// today (none at all for a station with no detections), with that date's
/// detections, species and recorded seconds, `judged` to the dates the
/// station listened to — the rule and floor the trend queries use
/// ([`super::trend::EFFORT_FLOOR_SHARE`] of its typical day, and a date the
/// ledger says nothing about counts as listened). A listened date with no
/// detections is a row with zero species; a date the station did not listen
/// to is no row at all, because how many species it heard is not known
/// (RES-14). Today is never judged: it is still being recorded.
fn judged_days_ctes(lookback_days: u32, has_effort_ledger: bool) -> String {
    let today = super::today_sql();
    let window = super::last_days(lookback_days);
    let back = lookback_days.saturating_sub(1);
    let effort = super::trend::effort_ctes(has_effort_ledger);
    let seconds = super::trend::effort_seconds("s.detection_date");
    let listened = super::trend::listened("effort_seconds", "typical");
    format!(
        "{effort}
counts AS (
    SELECT detection_date,
           COUNT(DISTINCT Com_Name) AS species,
           COUNT(*)                 AS total
    FROM detections_ts
    WHERE {window}
    GROUP BY detection_date
),
first_day AS (
    SELECT MIN(detection_date) AS d FROM detections_ts WHERE detection_date IS NOT NULL
),
spine AS (
    SELECT CAST(range AS DATE) AS detection_date
    FROM range(
        (SELECT CASE WHEN d IS NOT NULL THEN
             GREATEST(d, {today} - INTERVAL {back} DAYS) END FROM first_day)::TIMESTAMP,
        ({today} + INTERVAL 1 DAY)::TIMESTAMP,
        INTERVAL 1 DAY
    )
),
days AS (
    SELECT s.detection_date,
           COALESCE(c.species, 0) AS species,
           COALESCE(c.total, 0)   AS total,
           {seconds}              AS effort_seconds,
           l.typical              AS typical
    FROM spine s
    LEFT JOIN counts c USING (detection_date)
    LEFT JOIN effort e ON e.day = s.detection_date
    CROSS JOIN ledger l
),
judged AS (
    SELECT detection_date, species, total
    FROM days
    WHERE detection_date = {today} OR {listened}
)"
    )
}

/// Daily species richness (count of distinct species per day), for the
/// days the station listened to — see `judged_days_ctes`.
#[derive(Debug, Clone)]
pub struct DailyRichness {
    /// Look back this many days (default: 90).
    pub lookback_days: u32,
    /// Whether the store has a `recording_effort` table to read. `false`
    /// judges every day as listened; the executor sets it from the catalog.
    pub has_effort_ledger: bool,
}

impl Default for DailyRichness {
    fn default() -> Self {
        Self {
            lookback_days: 90,
            has_effort_ledger: false,
        }
    }
}

impl QueryPlan for DailyRichness {
    fn sql(&self) -> String {
        let judged = judged_days_ctes(self.lookback_days, self.has_effort_ledger);
        format!(
            "WITH {judged}
SELECT
    strftime(detection_date, '%Y-%m-%d') AS date,
    species                     AS species_richness,
    total                       AS total_detections
FROM judged
ORDER BY detection_date"
        )
    }
}

/// Shannon diversity index per day, for the days the station listened to —
/// see `judged_days_ctes`.
///
/// H′ = −Σ pᵢ ln pᵢ over the day's species. A listened day with no
/// detections has zero species and no H′ (there is no distribution to
/// measure); a day the station did not listen to has no row.
#[derive(Debug, Clone)]
pub struct DailyShannon {
    /// Look back this many days (default: 90).
    pub lookback_days: u32,
    /// Whether the store has a `recording_effort` table to read. `false`
    /// judges every day as listened; the executor sets it from the catalog.
    pub has_effort_ledger: bool,
}

impl Default for DailyShannon {
    fn default() -> Self {
        Self {
            lookback_days: 90,
            has_effort_ledger: false,
        }
    }
}

impl QueryPlan for DailyShannon {
    fn sql(&self) -> String {
        let window = super::last_days(self.lookback_days);
        let judged = judged_days_ctes(self.lookback_days, self.has_effort_ledger);
        // Manual Shannon: -SUM(p * ln(p)) where p = count/total per species-day
        format!(
            "WITH {judged},
species_daily AS (
    SELECT
        detection_date,
        Com_Name,
        COUNT(*) AS n
    FROM detections_ts
    WHERE {window}
    GROUP BY detection_date, Com_Name
),
totals AS (
    SELECT
        detection_date,
        SUM(n) AS total
    FROM species_daily
    GROUP BY detection_date
),
shannon AS (
    SELECT
        sd.detection_date,
        -SUM((sd.n * 1.0 / t.total) * ln(sd.n * 1.0 / t.total)) AS shannon_h,
        -SUM((sd.n * 1.0 / t.total) * ln(sd.n * 1.0 / t.total))
            / NULLIF(ln(COUNT(DISTINCT sd.Com_Name)), 0) AS pielou_evenness
    FROM species_daily sd
    JOIN totals t ON sd.detection_date = t.detection_date
    GROUP BY sd.detection_date
)
SELECT
    strftime(j.detection_date, '%Y-%m-%d') AS date,
    j.species                              AS species_richness,
    j.total                                AS total_detections,
    h.shannon_h,
    h.pielou_evenness
FROM judged j
LEFT JOIN shannon h USING (detection_date)
ORDER BY j.detection_date"
        )
    }
}

/// Species accumulation curve: cumulative new species seen over time.
///
/// Shows how species discoveries accumulate — useful for assessing how long
/// it takes to characterise a site's avifauna.
#[derive(Debug, Clone, Default)]
pub struct AccumulationCurve {
    /// Start date (ISO-8601), or earliest available if `None`.
    pub from_date: Option<String>,
    /// End date (ISO-8601), or today if `None`.
    pub to_date: Option<String>,
}

impl QueryPlan for AccumulationCurve {
    fn sql(&self) -> String {
        // A species seen only on rows whose date does not parse has no first
        // date, and a NULL one cannot be reported as a day.
        let mut where_parts = vec!["detection_date IS NOT NULL".to_owned()];
        if let Some(from) = &self.from_date {
            let esc = from.replace('\'', "''");
            where_parts.push(format!("detection_date >= '{esc}'"));
        }
        if let Some(to) = &self.to_date {
            let esc = to.replace('\'', "''");
            where_parts.push(format!("detection_date <= '{esc}'"));
        }
        let where_sql = format!("WHERE {}", where_parts.join(" AND "));
        format!(
            "WITH first_seen AS (
    SELECT
        Com_Name,
        MIN(detection_date) AS first_date
    FROM detections_ts
    {where_sql}
    GROUP BY Com_Name
)
SELECT
    strftime(first_date, '%Y-%m-%d') AS date,
    COUNT(*)              AS new_species_today,
    SUM(COUNT(*)) OVER (
        ORDER BY first_date
        ROWS UNBOUNDED PRECEDING
    )                     AS cumulative_species
FROM first_seen
GROUP BY first_date
ORDER BY first_date"
        )
    }
}

/// Top N species by detection count over a date window.
#[derive(Debug, Clone)]
pub struct TopSpeciesByCount {
    /// Look back this many days (default: 30).
    pub lookback_days: u32,
    /// Maximum species to return (default: 20).
    pub limit: u32,
}

impl Default for TopSpeciesByCount {
    fn default() -> Self {
        Self {
            lookback_days: 30,
            limit: 20,
        }
    }
}

impl QueryPlan for TopSpeciesByCount {
    fn sql(&self) -> String {
        let window = super::last_days(self.lookback_days);
        let limit = self.limit;
        format!(
            "SELECT
    Com_Name                 AS species,
    COUNT(*)                 AS detection_count,
    AVG(Confidence)          AS avg_confidence,
    strftime(MIN(detection_date), '%Y-%m-%d') AS first_seen,
    strftime(MAX(detection_date), '%Y-%m-%d') AS last_seen,
    COUNT(DISTINCT detection_date) AS active_days
FROM detections_ts
WHERE {window}
GROUP BY Com_Name
ORDER BY detection_count DESC
LIMIT {limit}"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daily_richness_sql() {
        let q = DailyRichness::default();
        let sql = q.sql();
        assert!(sql.contains("COUNT(DISTINCT Com_Name)"));
        assert!(sql.contains("GROUP BY detection_date"));
        assert!(!sql.contains("recording_effort"), "no ledger, no join");
        let with_ledger = DailyRichness {
            has_effort_ledger: true,
            ..DailyRichness::default()
        };
        assert!(with_ledger.sql().contains("recording_effort"));
    }

    #[test]
    fn shannon_sql_has_ln() {
        let q = DailyShannon::default();
        let sql = q.sql();
        assert!(sql.contains("ln("));
        assert!(sql.contains("pielou_evenness"));
    }

    #[test]
    fn accumulation_sql_has_cumulative_sum() {
        let q = AccumulationCurve::default();
        let sql = q.sql();
        assert!(sql.contains("SUM(COUNT(*)) OVER"));
        assert!(sql.contains("cumulative_species"));
    }
}
