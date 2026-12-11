//! Consolidated integration test harness.
//!
//! Combining integration test modules into a single harness binary avoids
//! relinking bundled `libduckdb` and `libonnxruntime` hundreds of times.

#[path = "../common/mod.rs"]
mod common;
#[path = "../station/mod.rs"]
mod station;

mod a_bad_config_edit_does_not_take_the_station_down;
mod a_container_has_the_memory_the_station_uses;
mod a_failed_read_is_not_defaulted_into_a_fact;
mod a_lost_database_is_reported_at_the_next_start;
mod a_second_instance_refuses_the_data_directory;
mod a_station_runs_on_the_models_it_can_load;
mod an_htmx_form_cannot_fail_silently;
#[cfg(feature = "analytics")]
mod analytics_divergence;
#[cfg(feature = "analytics")]
mod analytics_instant_upgrade;
#[cfg(feature = "analytics")]
mod analytics_view_ownership;
mod audio_pipeline;
mod birdnet_pi_keys_are_answered_by_the_doctor;
mod boot_smoke;
mod chunking_matches_birdnet_pi;
mod clock_steps_backwards;
mod container_can_run_what_the_daemon_spawns;
mod database_work_stays_off_the_async_runtime;
mod doctor_smoke;
mod documented_samples_match_the_build;
mod every_child_process_has_a_deadline;
mod every_clippy_allow_says_why;
mod every_config_key_is_known;
mod every_setting_has_a_home_in_the_browser;
mod file_names_match_birdnet_pi;
mod geomodel_week_follows_the_recording;
mod hls_live_audio;
mod imported_rows_keep_birdnet_pis_week_and_are_marked;
mod leap_year_agrees_with_the_scheduler;
mod local_day_boundary;
mod metrics_exposition_is_well_formed;
mod no_literal_reaches_a_credential_parameter;
mod no_secret_in_derived_debug_guard;
mod no_todo_ships_in_the_source;
mod notification_log_is_written;
mod offsite_backup_round_trip;
mod or_ignore_guard;
mod out_of_space;
mod parity_dump;
#[cfg(feature = "analytics")]
mod provenance_filter_two_stores;
mod resampler_matches_resampy_parity;
#[cfg(feature = "analytics")]
mod review_verdicts_apply;
mod sessions_survive_a_restart;
mod species_lists_match_birdnet_pi;
mod store_forward_e2e;
mod the_audit_log_records_what_happened;
mod the_ebird_export_is_a_checklist_ebird_can_accept;
mod the_ingest_writes_are_gated;
mod the_owner_is_told_what_became_of_the_models;
mod the_restart_endpoint_cannot_signal_a_test;
mod the_species_card_says_what_is_actually_missing;
mod the_station_can_diagnose_itself_from_a_browser;
mod v24_range_filter_every_week_matches_birdnet_pi;
#[cfg(feature = "analytics")]
mod web_analytics_dirty_data;
mod web_api;
mod web_api_admin;
mod web_api_analytics;
mod web_api_detections;
mod web_api_export;
mod web_api_images;
mod web_api_livestream;
mod web_api_migration;
mod web_api_onboarding;
mod web_api_pages;
mod web_api_quarantine;
mod web_api_species;
