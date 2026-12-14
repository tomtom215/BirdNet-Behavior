//! Consolidated integration test harness.
//!
//! Combining integration test modules into a single harness binary avoids
//! relinking bundled `libduckdb` and `libonnxruntime` hundreds of times.

#[cfg(feature = "analytics")]
mod a_renamed_species_is_one_species;
#[cfg(feature = "analytics")]
mod an_outage_has_no_richness;
#[cfg(feature = "analytics")]
mod an_outage_is_not_a_quiet_day;
#[cfg(feature = "analytics")]
mod queries_execute;
#[cfg(feature = "analytics")]
mod session_clock;
mod the_typical_day_is_the_ledgers_median;
#[cfg(feature = "analytics")]
mod top_species_name_the_species;
#[cfg(feature = "analytics")]
mod unplaceable_rows_do_not_fail_a_query;
#[cfg(feature = "analytics")]
mod what_the_numbers_mean;
#[cfg(feature = "analytics")]
mod year_over_year_finds_last_year;
