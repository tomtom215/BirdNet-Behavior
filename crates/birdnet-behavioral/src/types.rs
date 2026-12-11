//! Behavioral analytics result types.
//!
//! These types represent the output of duckdb-behavioral queries
//! applied to bird detection data.

use serde::Serialize;

/// A bird activity session (output of `sessionize`).
///
/// Groups continuous bird activity into sessions where a gap
/// greater than the threshold creates a new session.
#[derive(Debug, Clone, Serialize)]
pub struct ActivitySession {
    /// Species common name.
    pub species: String,
    /// Session identifier.
    pub session_id: u64,
    /// Number of detections in this session.
    pub detection_count: u32,
    /// Session start timestamp (ISO 8601).
    pub start_time: String,
    /// Session end timestamp (ISO 8601).
    pub end_time: String,
    /// Session duration in seconds.
    pub duration_secs: u64,
    /// The capture source the row is about when the query was asked with
    /// [`SourceScope::partition_by_source`]; absent (and not serialised) when
    /// sources were pooled, which is the default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Species retention data (output of `retention`).
///
/// Tracks how many species return after their first detection,
/// measured at various day intervals.
#[derive(Debug, Clone, Serialize)]
pub struct SpeciesRetention {
    /// Species common name.
    pub species: String,
    /// Retention rates at specified intervals.
    /// Key: day interval (e.g., 1, 7, 30), Value: retention rate (0.0-1.0).
    pub retention_rates: Vec<RetentionRate>,
    /// Weeks this species was heard in.
    pub weeks_present: u32,
    /// Weeks the station heard anything in — the denominator for
    /// [`Self::weeks_present`], so a station that was off is not read as a
    /// bird that was absent.
    pub station_weeks: u32,
    /// Classification from presence; see [`ResidencyType::classify`].
    pub classification: ResidencyType,
}

/// A single retention rate measurement.
#[derive(Debug, Clone, Serialize)]
pub struct RetentionRate {
    /// Days after a day the species was heard.
    pub days: u32,
    /// Of the eligible anchor days, the share after which the species was
    /// heard again within [`Self::days`] (0.0 - 1.0); `None` when no anchor
    /// is eligible, which is "nothing known", not "never returned".
    pub rate: Option<f64>,
    /// The anchor days the record extends at least [`Self::days`] beyond:
    /// the denominator of [`Self::rate`]. An anchor nearer the end of the
    /// record than that cannot be seen to return or not, and is left out.
    pub eligible: u32,
}

/// Species residency classification, from how much of the station's time
/// the species was present.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub enum ResidencyType {
    /// Heard in more than 70 % of the weeks the station recorded.
    Resident,
    /// Heard in 30–70 % of them: a seasonal visitor.
    Regular,
    /// Heard in fewer: passing through.
    Migrant,
    /// Every detection within one week, on a station with at least four
    /// weeks of history: a single visit.
    Rarity,
}

impl ResidencyType {
    /// Classify from presence: `weeks_present` of the station's
    /// `station_weeks`, with `span_days` between the first detection and the
    /// last.
    ///
    /// This replaced a classification from the longest retention rate, which
    /// could not separate these: "seen again within N days" is true on every
    /// day of a bird's presence but the last of each run, so a passage
    /// migrant, a five-day vagrant and a summer breeder all came out
    /// Resident.
    ///
    /// A station younger than four weeks has no rarities: a bird heard all
    /// five days of a five-day-old station has not been shown to be a visitor.
    #[must_use]
    pub fn classify(weeks_present: u32, station_weeks: u32, span_days: u32) -> Self {
        if span_days < 7 && station_weeks >= 4 {
            return Self::Rarity;
        }
        let share = f64::from(weeks_present) / f64::from(station_weeks.max(1));
        if share > 0.7 {
            Self::Resident
        } else if share > 0.3 {
            Self::Regular
        } else {
            Self::Migrant
        }
    }
}

/// Dawn chorus funnel result (output of `window_funnel`).
///
/// Tracks how many "steps" of an expected species sequence occur.
#[derive(Debug, Clone, Serialize)]
pub struct ChorusFunnel {
    /// Date of the dawn chorus observation.
    pub date: String,
    /// Number of funnel steps completed (0 = none matched).
    pub steps_completed: u32,
    /// Total steps in the funnel definition.
    pub total_steps: u32,
    /// Species sequence that was matched.
    pub matched_species: Vec<String>,
    /// The capture source the row is about when the query was asked with
    /// [`SourceScope::partition_by_source`]; absent (and not serialised) when
    /// sources were pooled, which is the default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Dawn chorus funnel step timings (output of `window_funnel_events`, v0.8.0).
///
/// Like [`ChorusFunnel`] but reports *when* each completed step was satisfied,
/// so the UI can show the actual progression (e.g. Robin 05:42 → Blackbird
/// 05:51 → Wren 06:03) rather than just how many steps were reached.
#[derive(Debug, Clone, Serialize)]
pub struct ChorusFunnelEvents {
    /// Date of the dawn chorus observation.
    pub date: String,
    /// Timestamp each completed step fired, in funnel order (ISO 8601).
    /// Its length equals the number of steps completed that day.
    pub step_times: Vec<String>,
    /// The expected species sequence; pair `species_sequence[i]` with
    /// `step_times[i]` for the completed steps.
    pub species_sequence: Vec<String>,
    /// The capture source the row is about when the query was asked with
    /// [`SourceScope::partition_by_source`]; absent (and not serialised) when
    /// sources were pooled, which is the default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Sequence pattern match result (output of `sequence_match`).
#[derive(Debug, Clone, Serialize)]
pub struct PatternMatch {
    /// Date the pattern was observed.
    pub date: String,
    /// Whether the full pattern was matched.
    pub matched: bool,
    /// Species involved in the pattern.
    pub species_sequence: Vec<String>,
    /// The capture source the row is about when the query was asked with
    /// [`SourceScope::partition_by_source`]; absent (and not serialised) when
    /// sources were pooled, which is the default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Sequence pattern occurrence count (output of `sequence_count`, v0.8.0).
///
/// Like [`PatternMatch`] but reports *how many* non-overlapping times the
/// ordered sequence occurred that day, not merely whether it happened at all.
#[derive(Debug, Clone, Serialize)]
pub struct PatternCount {
    /// Date the pattern was observed.
    pub date: String,
    /// Number of non-overlapping occurrences of the ordered sequence.
    pub count: u64,
    /// Species involved in the pattern.
    pub species_sequence: Vec<String>,
    /// The capture source the row is about when the query was asked with
    /// [`SourceScope::partition_by_source`]; absent (and not serialised) when
    /// sources were pooled, which is the default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// The windows, in minutes, the chorus is looked at through.
///
/// For each, how many voices have come together in order within it. They run roughly a doubling
/// apart, from "heard together" to the whole dawn, and end at the five hours 04:00 to 08:59 holds.
pub const ASSEMBLY_WINDOWS: [u32; 14] = [1, 2, 3, 5, 8, 12, 20, 30, 45, 60, 90, 120, 180, 300];

/// What [`crate::connection::AnalyticsDb::assembly`] asks: an ordered list of voices, the windows
/// to try, the hours of the morning to look in and the first day to count.
#[derive(Debug, Clone)]
pub struct AssemblyParams {
    /// The voices in the order the chorus is expected to build, first to join first (2..=32).
    pub species_sequence: Vec<String>,
    /// The windows in minutes, strictly increasing, each 1 to 1440, at most 24 of them.
    pub windows_minutes: Vec<u32>,
    /// First hour of the day to look in (inclusive).
    pub hour_start: u32,
    /// Last hour of the day to look in (inclusive).
    pub hour_end: u32,
    /// The first date to count, `YYYY-MM-DD`.
    pub since: String,
    /// Which capture sources to read and whether to keep them apart. The
    /// default pools every source, as every query did before the analytics
    /// copy carried `Source`.
    pub scope: SourceScope,
}

/// How far the chorus got on one morning, through each window (output of `window_funnel`).
///
/// `depths[i]` is how many of the leading voices, in order, were heard within
/// `windows_minutes[i]` of each other at some point that morning: the longest in-order chain
/// that fits the window, wherever in the morning it falls. It never falls as the window grows
/// (a longer window can only allow more), and the boundary is inclusive: a chain exactly ten
/// minutes from first to last is found by a ten-minute window and not by a nine-minute one. `0`
/// means none of the voices was heard in the hours looked at; `1` means only the first was, or
/// the others were heard out of order.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Assembly {
    /// The morning, `YYYY-MM-DD`.
    pub date: String,
    /// The depth reached within each window, in the order of the windows asked for.
    pub depths: Vec<u32>,
    /// The capture source the row is about when the query was asked with
    /// [`SourceScope::partition_by_source`]; absent (and not serialised) when
    /// sources were pooled, which is the default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Who is heard shortly after whom (output of `sequence_count` with a time constraint).
///
/// `exchanges[i][j]` is how many times `species[i]` was heard and then `species[j]` within
/// `within_secs` seconds, on the same day, counted without overlap: one bird singing three times
/// before one reply is one exchange, not three. The same instant is not a reply (birds heard in
/// one audio chunk share an instant), and a bird is not its own reply, so the diagonal is zero.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Answers {
    /// The species compared, most heard first (stored common names).
    pub species: Vec<String>,
    /// How many times each was heard in the window.
    pub heard: Vec<i64>,
    /// `exchanges[row][column]`: the row species, then the column species within the window.
    pub exchanges: Vec<Vec<i64>>,
    /// Days of the window on which at least one of these species was heard.
    pub days_heard: i64,
    /// The time allowed for a reply, in seconds.
    pub within_secs: u32,
}

/// Sequence pattern *match timings* (output of `sequence_match_events`, v0.8.0).
///
/// Like [`PatternMatch`] but reports *when* each step of the ordered sequence
/// fired (ISO 8601). On a day that doesn't complete the sequence, `step_times`
/// holds the timestamps of the longest in-order prefix reached (e.g. two of
/// three steps), mirroring `window_funnel_events`; a full match has one
/// timestamp per step, so `step_times.len() == species_sequence.len()`
/// identifies the days [`PatternCount`] also counts.
#[derive(Debug, Clone, Serialize)]
pub struct PatternMatchEvents {
    /// Date the pattern was evaluated.
    pub date: String,
    /// Timestamp each matched step fired, in sequence order (ISO 8601). Its
    /// length is the longest in-order prefix reached that day. Pair
    /// `species_sequence[i]` with `step_times[i]`.
    pub step_times: Vec<String>,
    /// Species involved in the pattern.
    pub species_sequence: Vec<String>,
    /// The capture source the row is about when the query was asked with
    /// [`SourceScope::partition_by_source`]; absent (and not serialised) when
    /// sources were pooled, which is the default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Next species prediction (output of `sequence_next_node`).
#[derive(Debug, Clone, Serialize)]
pub struct NextSpeciesPrediction {
    /// The trigger species.
    pub after_species: String,
    /// Predicted next species.
    pub predicted_species: String,
    /// Number of times this sequence was observed.
    pub frequency: u64,
    /// Share of the sessions with any successor in which it was the one (0.0 - 1.0): not of
    /// every session the trigger was heard in, since one the trigger closes has no successor.
    pub probability: f64,
}

/// Previous species prediction (output of `sequence_next_node` run
/// `backward`): what is heard immediately before the trigger's first detection
/// in a session.
#[derive(Debug, Clone, Serialize)]
pub struct PreviousSpeciesPrediction {
    /// The trigger species.
    pub before_species: String,
    /// Species heard immediately before it.
    pub predicted_species: String,
    /// Number of sessions in which it did.
    pub frequency: u64,
    /// Share of the sessions with any predecessor (0.0 - 1.0).
    pub probability: f64,
}

/// Which capture sources a behavioural query reads, and whether it keeps them
/// apart (MSC-06).
///
/// A station with several microphones or cameras records each detection with
/// its source (`detections.Source`: an RTSP stream id, or `local`; NULL where
/// unknown, as in imported BirdNET-Pi history). Pooled, a robin on one
/// microphone and a wren on another 200 m away are one soundscape: the wren
/// "answers" the robin, and one bird heard by two microphones is two events at
/// one instant inside one session.
///
/// The default is pooled and unfiltered, which is what every query answered
/// before the analytics copy carried the column, so a caller that does not ask
/// gets the same rows it always did. Which default a station *should* get
/// depends on whether its sources overhear one another, which is not decided
/// here.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceScope {
    /// Read only detections from this source. `None` reads every source,
    /// including rows of unknown source.
    pub source: Option<String>,
    /// Sessionise and sequence each source on its own: a detection on one
    /// source never continues a session, completes a sequence or answers a
    /// detection on another. Rows of unknown source form one group of their
    /// own. Per-day and per-session results then carry their source.
    pub partition_by_source: bool,
}

/// Parameters for a sessionize query.
#[derive(Debug, Clone)]
pub struct SessionizeParams {
    /// Species to analyze (None = all species).
    pub species: Option<String>,
    /// Gap threshold that defines a new session.
    pub gap_minutes: u32,
    /// Maximum number of sessions to return.
    pub limit: u32,
    /// Which capture sources to read and whether to keep them apart. The
    /// default pools every source, as every query did before the analytics
    /// copy carried `Source`.
    pub scope: SourceScope,
}

impl Default for SessionizeParams {
    fn default() -> Self {
        Self {
            species: None,
            gap_minutes: 30,
            limit: 100,
            scope: SourceScope::default(),
        }
    }
}

/// Parameters for a retention query.
#[derive(Debug, Clone)]
pub struct RetentionParams {
    /// Day intervals to measure retention at.
    pub intervals: Vec<u32>,
    /// Minimum number of detections for a species to be listed.
    ///
    /// Detections, as the name says. It used to count distinct detection
    /// days, which at the default of five kept almost every Rarity — one to a
    /// few days of presence by definition — off the table.
    pub min_detections: u32,
}

impl Default for RetentionParams {
    fn default() -> Self {
        Self {
            intervals: vec![1, 2, 3, 7, 14, 30],
            min_detections: 5,
        }
    }
}

/// Parameters for a funnel query.
#[derive(Debug, Clone)]
pub struct FunnelParams {
    /// Ordered list of species expected in the funnel.
    pub species_sequence: Vec<String>,
    /// Time window for the funnel (in minutes).
    pub window_minutes: u32,
    /// Hours of day to analyze (e.g., 4-8 for dawn).
    pub hour_start: u32,
    /// End hour.
    pub hour_end: u32,
    /// Which capture sources to read and whether to keep them apart. The
    /// default pools every source, as every query did before the analytics
    /// copy carried `Source`.
    pub scope: SourceScope,
}

/// Canonical scientific names paired with fallback English common names for
/// default five-species dawn-chorus funnel/assembly queries when a station has
/// no local detections yet.
pub const DEFAULT_FUNNEL_SPECIES: [(&str, &str); 5] = [
    ("Erithacus rubecula", "European Robin"),
    ("Turdus merula", "Common Blackbird"),
    ("Turdus philomelos", "Song Thrush"),
    ("Troglodytes troglodytes", "Eurasian Wren"),
    ("Parus major", "Great Tit"),
];

/// Canonical scientific names paired with fallback English common names for
/// default three-species dawn sequence queries when a station has no local
/// detections yet.
pub const DEFAULT_PATTERN_SPECIES: [(&str, &str); 3] = [
    ("Erithacus rubecula", "European Robin"),
    ("Turdus merula", "Common Blackbird"),
    ("Troglodytes troglodytes", "Eurasian Wren"),
];

impl Default for FunnelParams {
    fn default() -> Self {
        Self {
            species_sequence: vec![
                "European Robin".into(),
                "Eurasian Blackbird".into(),
                "Song Thrush".into(),
                "Eurasian Wren".into(),
                "Great Tit".into(),
            ],
            window_minutes: 120,
            hour_start: 4,
            hour_end: 8,
            scope: SourceScope::default(),
        }
    }
}

/// Parameters for a sequence-pattern match query (`sequence_match`).
#[derive(Debug, Clone)]
pub struct PatternParams {
    /// Ordered species the pattern must match, in sequence.
    pub species_sequence: Vec<String>,
    /// Optional maximum gap between consecutive steps. `None` = any gap.
    pub max_gap_minutes: Option<u32>,
    /// First hour of day to consider (e.g. 4 for dawn).
    pub hour_start: u32,
    /// Last hour of day to consider (inclusive).
    pub hour_end: u32,
    /// Which capture sources to read and whether to keep them apart. The
    /// default pools every source, as every query did before the analytics
    /// copy carried `Source`.
    pub scope: SourceScope,
}

impl Default for PatternParams {
    fn default() -> Self {
        Self {
            species_sequence: vec![
                "European Robin".into(),
                "Eurasian Blackbird".into(),
                "Eurasian Wren".into(),
            ],
            max_gap_minutes: None,
            hour_start: 4,
            hour_end: 8,
            scope: SourceScope::default(),
        }
    }
}

#[cfg(test)]
mod tests {

    /// A bird heard every day of a five-day-old station has not been shown to
    /// be a visitor; the same five days on a station with a year behind it
    /// are a single visit.
    #[test]
    fn a_young_station_has_no_rarities() {
        use super::ResidencyType;
        assert_eq!(ResidencyType::classify(1, 1, 4), ResidencyType::Resident);
        assert_eq!(ResidencyType::classify(1, 52, 4), ResidencyType::Rarity);
    }
    use super::*;

    #[test]
    fn default_sessionize_params() {
        let params = SessionizeParams::default();
        assert_eq!(params.gap_minutes, 30);
        assert_eq!(params.limit, 100);
        assert!(params.species.is_none());
    }

    #[test]
    fn default_retention_params() {
        let params = RetentionParams::default();
        assert_eq!(params.intervals, vec![1, 2, 3, 7, 14, 30]);
        assert_eq!(params.min_detections, 5);
    }

    #[test]
    fn default_funnel_params() {
        let params = FunnelParams::default();
        assert_eq!(params.species_sequence.len(), 5);
        assert_eq!(params.species_sequence[0], "European Robin");
        assert_eq!(params.window_minutes, 120);
    }

    #[test]
    fn residency_classification() {
        assert_eq!(ResidencyType::Resident, ResidencyType::Resident);
        assert_ne!(ResidencyType::Migrant, ResidencyType::Rarity);
    }
}
