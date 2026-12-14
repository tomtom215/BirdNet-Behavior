//! Consolidated integration test harness.
//!
//! Combining integration test modules into a single harness binary avoids
//! relinking bundled `libduckdb` and `libonnxruntime` hundreds of times.

#[cfg(feature = "analytics")]
mod a_listened_week_without_the_bird_is_a_zero;
#[cfg(feature = "analytics")]
mod a_renamed_species_is_one_species;
#[cfg(feature = "analytics")]
mod arrival_is_not_one_stray_day;
#[cfg(feature = "analytics")]
mod effort_rate_counts_what_was_listened_to;
#[cfg(feature = "analytics")]
mod import_undo_mirror;
#[cfg(feature = "analytics")]
mod iso_week_is_iso;
#[cfg(feature = "analytics")]
mod phenology_execute;
#[cfg(feature = "analytics")]
mod reporting_frequency_divides_by_listened_days;
#[cfg(feature = "analytics")]
mod retention_does_not_read_the_end_of_the_record_as_absence;
#[cfg(feature = "analytics")]
mod retention_reaches_only_as_far_as_its_longest_interval;
