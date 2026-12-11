//! BirdNet-Behavior: Real-time acoustic bird classification with behavioral analytics.
//!
//! Single binary entry point that starts all subsystems:
//! - Detection pipeline (audio capture → ML inference → reporting)
//! - Web server (REST API, WebSocket, HTMX, admin panel)
//! - Database management (`SQLite` operational + `DuckDB` analytics)
//! - External integrations (`BirdWeather`, notifications)
//! - BirdNET-Pi migration tooling

mod app;
mod capture;
mod channel_report;
mod cli;
mod daemon;
mod doctor;
mod helpers;
mod integrations;
mod log_capture;
mod log_filter;
mod maintenance;
mod sd_notify;
mod support;
mod weekly_report;

use tracing_subscriber::prelude::*;
use tracing_subscriber::{EnvFilter, reload};

use cli::Cli;
use helpers::{run_backup, run_integrity_check};

/// The mutually-exclusive top-level action the binary takes, decided from
/// the parsed CLI before any subsystem is built.
///
/// Extracted from `main` so the precedence rules — maintenance commands and
/// the doctor preflight each short-circuit the server — are unit-testable
/// without standing up tokio, a TCP listener, or a database. `main` was at
/// 0 % coverage because every decision lived inside the async orchestrator;
/// pulling the decision out into a pure function lets the contract be pinned
/// by tests (carryover item A2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    /// `--check-db`: run a `SQLite` integrity check and exit.
    CheckDb,
    /// `--apply-config`: validate and install a configuration file, restart,
    /// and exit. The path is read from the CLI at dispatch.
    ApplyConfig,
    /// `--backup-db`: take a hot backup and exit.
    BackupDb,
    /// `--refresh-extension`: reinstall the behavioral `DuckDB` extension and exit.
    RefreshExtension,
    /// `--verify-extension`: prove the behavioral `DuckDB` extension loads, and exit.
    VerifyExtension,
    /// `--channel-report`: record from the microphone and report what each
    /// stereo-to-mono reduction would deliver, then exit.
    ChannelReport,
    /// `--migration-report`: describe what a pending data-rewriting migration
    /// would change, without applying it, then exit.
    MigrationReport,
    /// `--import-birdnet-pi-conf`: read a BirdNET-Pi installation's settings
    /// and show, or with `--apply-import` write, what they become; then exit.
    ImportBirdnetPiConf,
    /// `--import-birdnet-pi-clips`: find, or with `--apply-import` bring
    /// across, the recordings of imported detections; then exit.
    ImportBirdnetPiClips,
    /// `--rebuild-species-summary`: recompute the maintained per-species
    /// totals from the detections and exit.
    RebuildSpeciesSummary,
    /// `--install-model`: fetch and verify a classifier from the catalogue,
    /// then exit.
    InstallModel,
    /// `--switch-classifier`: verify an installed catalogue classifier on disk
    /// and atomically update `birdnet.conf` with a backup, then exit.
    SwitchClassifier,
    /// `--doctor` / `--doctor-json`: print diagnostics and exit with a
    /// status-derived code. Carries the chosen render format.
    Doctor(doctor::Format),
    /// `--decrypt-backup`: turn an offsite `.bnb` file back into a database
    /// and exit. Paths are read from the CLI at dispatch rather than carried
    /// here, so `Action` stays `Copy`.
    DecryptBackup,
    /// `--support-bundle`: collect a redacted diagnostic archive and exit.
    /// The destination is read from the CLI at dispatch rather than carried
    /// here, so `Action` stays `Copy`.
    SupportBundle,
    /// No short-circuit flag set: start the detection daemon + web server.
    RunServer,
}

/// Decide which top-level [`Action`] the parsed CLI selects.
///
/// Precedence matches the original inline `if` chain in `main`:
/// `--check-db` > `--backup-db` > doctor preflight > run the server. The
/// first matching flag wins, so e.g. `--check-db --doctor` runs the
/// integrity check and never reaches the doctor. `--fix` implies the doctor
/// (it runs safe repairs, then the diagnostic).
const fn dispatch_subcommand(cli: &Cli) -> Action {
    if cli.check_db {
        Action::CheckDb
    } else if cli.apply_config.is_some() {
        Action::ApplyConfig
    } else if cli.backup_db {
        Action::BackupDb
    } else if cli.refresh_extension {
        Action::RefreshExtension
    } else if cli.verify_extension {
        Action::VerifyExtension
    } else if cli.channel_report {
        Action::ChannelReport
    } else if cli.migration_report {
        Action::MigrationReport
    } else if cli.import_birdnet_pi_conf.is_some() {
        Action::ImportBirdnetPiConf
    } else if cli.import_birdnet_pi_clips.is_some() {
        Action::ImportBirdnetPiClips
    } else if cli.rebuild_species_summary {
        Action::RebuildSpeciesSummary
    } else if cli.decrypt_backup.is_some() {
        Action::DecryptBackup
    } else if cli.support_bundle.is_some() {
        Action::SupportBundle
    } else if cli.install_model.is_some() {
        Action::InstallModel
    } else if cli.switch_classifier.is_some() {
        Action::SwitchClassifier
    } else if cli.doctor || cli.doctor_json || cli.fix || cli.doctor_gate {
        // `--doctor-json` wins the format choice when both are passed so a
        // monitoring script that sets both still gets machine-readable output.
        // `--fix` alone implies the human-readable doctor.
        let format = if cli.doctor_json {
            doctor::Format::Json
        } else {
            doctor::Format::Text
        };
        Action::Doctor(format)
    } else {
        Action::RunServer
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // `parse_tracked`, not `parse`: it additionally records which arguments the
    // operator really supplied, which is what lets a value set in the admin UI
    // beat a clap `default_value` while still losing to an explicit flag.
    let mut cli = Cli::parse_tracked();

    // Resolve the log filter before anything else: a startup problem that is
    // only visible at `debug` is exactly the one an operator needs to have
    // turned on *before* the run that reproduces it.
    //
    // `RUST_LOG` still wins outright — a developer who exported it means it —
    // and only when it is absent do the config file's `LOG_LEVEL` /
    // `LOG_MODULES` apply. The CLI beats the config in turn, so
    // `--log-modules audio=debug` works on a station whose config says
    // otherwise without editing the file.
    let early_config = birdnet_core::config::Config::load_from(&cli.config).ok();
    let (composed, log_warnings) = log_filter::compose(
        cli.log_level
            .as_deref()
            .or_else(|| early_config.as_ref().and_then(|c| c.get("LOG_LEVEL"))),
        cli.log_modules
            .as_deref()
            .or_else(|| early_config.as_ref().and_then(|c| c.get("LOG_MODULES"))),
    );

    // Use a reloadable filter so SIGHUP can change the log level at runtime.
    let startup_rust_log = std::env::var("RUST_LOG").ok();
    let env_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(composed.clone()));
    let (filter_layer, reload_handle) = reload::Layer::new(env_filter);

    // The broadcaster is built here, before the subscriber, and handed to
    // `AppState` further down — the layer has to exist at `init()` time and
    // the state does not exist yet, so one of the two has to be created early.
    // It is the same object both ends of the admin log viewer see; there is no
    // second one anywhere.
    let log_broadcaster = birdnet_web::routes::admin::logs::LogBroadcaster::new();
    // The on-disk ERROR/WARN log only exists for the long-running server. A
    // `--doctor` or `--support-bundle` invocation writing to it would put the
    // act of *diagnosing* the station into the station's own evidence, and
    // `--support-bundle` reads this very file.
    let error_log = matches!(dispatch_subcommand(&cli), Action::RunServer)
        .then(|| log_capture::error_log_path(&helpers::db_path_from_config(early_config.as_ref())));

    // Send logs to stderr (Unix convention) so stdout stays clean for
    // structured output like `--doctor-json`.
    tracing_subscriber::registry()
        .with(filter_layer)
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
        .with(log_capture::LogCapture::new(
            log_broadcaster.clone(),
            error_log,
        ))
        .init();

    // Reported after the subscriber is installed so they land in the journal
    // like everything else. A filter directive that was ignored has to say so:
    // silently dropping it is indistinguishable from a subsystem with nothing
    // to report, which is the state the operator was trying to change.
    for warning in &log_warnings {
        tracing::warn!("{warning}");
    }

    // SIGHUP re-reads LOG_LEVEL / LOG_MODULES from the config file, so a
    // log level can change without a restart: edit birdnet.conf, then
    // `systemctl reload birdnet-behavior` (the unit's ExecReload sends it).
    #[cfg(unix)]
    {
        let handle = reload_handle;
        let reload_cli = cli.clone();
        tokio::spawn(async move {
            let mut sighup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
                .expect("failed to install SIGHUP handler");
            loop {
                sighup.recv().await;
                let (spec, warnings) = reload_filter_spec(&reload_cli, startup_rust_log.as_deref());
                for warning in &warnings {
                    tracing::warn!("{warning}");
                }
                match handle.reload(EnvFilter::new(&spec)) {
                    Ok(()) => tracing::info!(filter = %spec, "log filter reloaded via SIGHUP"),
                    Err(e) => tracing::error!(error = %e, "failed to reload log filter"),
                }
            }
        });
    }

    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        config = %cli.config.display(),
        "starting BirdNet-Behavior"
    );

    // Load configuration (optional — may not exist on fresh installs).
    let config = inspect_startup_config(
        &cli.config,
        birdnet_core::config::Config::load_from(&cli.config),
    );

    for unknown in helpers::env_keys::unknown_env_vars() {
        tracing::warn!(name = %unknown.name, "{unknown}");
    }

    // What the browser installed and chose is what this start runs: a station
    // with no `--model`, `MODEL_PATH` or watch directory looks in its model
    // directory for the default classifier and uses a stream directory of its
    // own, instead of starting with the web page and no listening.
    apply_station_defaults(&mut cli, config.as_ref());

    // Maintenance commands and the doctor preflight each run and exit before
    // any subsystem is constructed. The decision is a pure function so its
    // precedence is unit-tested; `main` only carries out the chosen action,
    // delegating the server orchestration to `app::run`.
    match dispatch_subcommand(&cli) {
        Action::CheckDb => return run_integrity_check(config.as_ref()),
        Action::ApplyConfig => {
            let candidate = cli.apply_config.clone().unwrap_or_default();
            let code = helpers::startup_config::run_apply_config(&candidate, &cli.config);
            std::process::exit(code);
        }
        Action::BackupDb => return run_backup(config.as_ref()),
        Action::RefreshExtension => return helpers::run_refresh_extension(&cli, config.as_ref()),
        Action::VerifyExtension => return helpers::run_verify_extension(&cli, config.as_ref()),
        Action::ChannelReport => {
            let code = channel_report::run(&cli, config.as_ref());
            std::process::exit(code);
        }
        Action::MigrationReport => return helpers::run_migration_report(config.as_ref()),
        Action::ImportBirdnetPiConf => {
            let code = helpers::migrate_cli::run_import_conf(&cli, config.as_ref());
            std::process::exit(code);
        }
        Action::ImportBirdnetPiClips => {
            let code = helpers::migrate_cli::run_import_clips(&cli, config.as_ref());
            std::process::exit(code);
        }
        Action::RebuildSpeciesSummary => {
            return helpers::run_rebuild_species_summary(config.as_ref());
        }
        Action::Doctor(format) => {
            let code = doctor::run_with_format(&cli, config.as_ref(), format);
            std::process::exit(code);
        }
        Action::DecryptBackup => {
            let code = helpers::offsite::run_decrypt(&cli, config.as_ref());
            std::process::exit(code);
        }
        Action::InstallModel => {
            let id = cli.install_model.clone().unwrap_or_default();
            // `spawn_blocking` because the installer builds a
            // `reqwest::blocking` client, and that panics when constructed
            // inside a tokio runtime — which this is. `birdnet-integrations`
            // says so in its own header ("callers should wrap in
            // `tokio::task::spawn_blocking`"); running the command is what
            // caught it not being done.
            let dest = helpers::models::model_dir(config.as_ref());
            let from = cli.from_file.clone();
            let code = tokio::task::spawn_blocking(move || {
                helpers::models::install_from_catalogue(&id, &dest, from.as_deref())
            })
            .await
            .unwrap_or(1);
            std::process::exit(code);
        }
        Action::SwitchClassifier => {
            let id = cli.switch_classifier.clone().unwrap_or_default();
            let dest = helpers::models::model_dir(config.as_ref());
            let conf_path = cli.config.clone();
            let code = tokio::task::spawn_blocking(move || {
                helpers::models::switch_classifier(&id, &conf_path, &dest)
            })
            .await
            .unwrap_or(1);
            std::process::exit(code);
        }
        Action::SupportBundle => {
            let dest = cli
                .support_bundle
                .clone()
                .unwrap_or_else(support::default_path);
            let code = support::run(&cli, config.as_ref(), &dest);
            std::process::exit(code);
        }
        Action::RunServer => {
            let result = app::run(cli, config, log_broadcaster).await;
            // A restart asked for from the browser on a station nothing
            // supervises: the server has finished shutting down, so run the
            // same program again in this process.
            if birdnet_web::restart::reexec_requested() {
                restart_in_place();
            }
            result
        }
    }
}

/// Replace this process with a fresh copy of the same program and arguments.
///
/// Returns only when that failed, after saying why and exiting nonzero, so that
/// a supervisor which does exist (a container restart policy) still gets to
/// start the station again.
#[cfg(unix)]
fn restart_in_place() {
    use std::os::unix::process::CommandExt as _;
    match birdnet_web::restart::reexec_command() {
        Ok(mut command) => {
            tracing::info!("restarting: running the program again");
            let error = command.exec();
            tracing::error!(%error, "could not restart in place; exiting so a supervisor can start the station");
        }
        Err(error) => {
            tracing::error!(%error, "could not find the program to restart; exiting");
        }
    }
    std::process::exit(1);
}

#[cfg(not(unix))]
fn restart_in_place() {}

/// Return the configured model label for startup logging: prefer `MODEL_PATH`,
/// fall back to legacy `MODEL`, and otherwise report `"default"`.
fn configured_model_label(c: &birdnet_core::config::Config) -> &str {
    c.get("MODEL_PATH")
        .or_else(|| c.get("MODEL"))
        .unwrap_or("default")
}

/// Log the outcome of loading `birdnet.conf` at startup, warning on unknown
/// keys and hinting at `--import-birdnet-pi-conf` when five or more legacy
/// BirdNET-Pi keys appear.
fn inspect_startup_config(
    path: &std::path::Path,
    loaded: Result<birdnet_core::config::Config, birdnet_core::config::ConfigError>,
) -> Option<birdnet_core::config::Config> {
    match loaded {
        Ok(c) => {
            tracing::info!(model = configured_model_label(&c), "configuration loaded");
            let unknown_keys = c.unknown_keys();
            for unknown in &unknown_keys {
                tracing::warn!(
                    key = %unknown.key,
                    config = %path.display(),
                    "{unknown}"
                );
            }
            if unknown_keys
                .iter()
                .filter(|u| u.birdnet_pi.is_some())
                .count()
                >= 5
            {
                tracing::info!(
                    config = %path.display(),
                    "this looks like a BirdNET-Pi birdnet.conf: Station, Data in the browser, or \
                     `--import-birdnet-pi-conf`, reads it and shows what each setting becomes here"
                );
            }
            Some(c)
        }
        Err(e) => {
            tracing::warn!(error = %e, "config not loaded, using defaults");
            None
        }
    }
}

/// Apply installed station defaults when running the server or `--doctor`.
fn apply_station_defaults(cli: &mut Cli, config: Option<&birdnet_core::config::Config>) {
    if matches!(
        dispatch_subcommand(cli),
        Action::RunServer | Action::Doctor(_)
    ) {
        let applied = helpers::station_defaults::apply(cli, config);
        if applied.classifier {
            tracing::info!(
                model = ?cli.model,
                range_filter = applied.range_filter,
                "no classifier is configured; using the BirdNET V2.4 installed in the model directory"
            );
        }
        if let Some(dir) = &applied.watch_dir {
            tracing::info!(dir = %dir.display(), "no watch directory is configured; capture segments go here");
        }
    }
}

/// The log filter a `SIGHUP` applies: the startup rule, read again.
///
/// `RUST_LOG` as the process started with it wins outright, as it did at
/// start; otherwise the flags beat the config file's `LOG_LEVEL` and
/// `LOG_MODULES`, which are re-read now. The handler used to re-read only the
/// process's own `RUST_LOG`, which nothing outside can change once it runs, so
/// a SIGHUP re-applied the startup filter and changed nothing.
fn reload_filter_spec(cli: &Cli, startup_rust_log: Option<&str>) -> (String, Vec<String>) {
    if let Some(env) = startup_rust_log.filter(|v| !v.trim().is_empty()) {
        return (env.to_owned(), Vec::new());
    }
    let config = birdnet_core::config::Config::load_from(&cli.config).ok();
    log_filter::compose(
        cli.log_level
            .as_deref()
            .or_else(|| config.as_ref().and_then(|c| c.get("LOG_LEVEL"))),
        cli.log_modules
            .as_deref()
            .or_else(|| config.as_ref().and_then(|c| c.get("LOG_MODULES"))),
    )
}

#[cfg(test)]
mod tests {
    //! Unit tests for the pure top-level dispatch.
    //!
    //! `main` itself binds a TCP listener and runs the axum server, so it
    //! can't be exercised in a unit test. Pulling the subcommand precedence
    //! into [`dispatch_subcommand`] lets the contract — which flag wins, and
    //! how `--doctor` / `--doctor-json` choose a render format — be pinned
    //! here instead of being implicitly trusted inside the orchestrator.

    use super::{Action, dispatch_subcommand};
    use crate::cli::Cli;
    use crate::doctor;
    use clap::Parser;

    fn cli(args: &[&str]) -> Cli {
        let mut full = vec!["birdnet-behavior"];
        full.extend_from_slice(args);
        Cli::parse_from(full)
    }

    #[test]
    fn no_flags_runs_the_server() {
        assert_eq!(dispatch_subcommand(&cli(&[])), Action::RunServer);
    }

    #[test]
    fn check_db_flag_selects_check_db() {
        assert_eq!(dispatch_subcommand(&cli(&["--check-db"])), Action::CheckDb);
    }

    #[test]
    fn backup_db_flag_selects_backup_db() {
        assert_eq!(
            dispatch_subcommand(&cli(&["--backup-db"])),
            Action::BackupDb
        );
    }

    #[test]
    fn refresh_extension_flag_selects_refresh_extension() {
        assert_eq!(
            dispatch_subcommand(&cli(&["--refresh-extension"])),
            Action::RefreshExtension
        );
    }

    #[test]
    fn migration_report_flag_selects_migration_report() {
        assert_eq!(
            dispatch_subcommand(&cli(&["--migration-report"])),
            Action::MigrationReport
        );
    }

    /// The BirdNET-Pi imports are run-and-exit commands, ahead of the doctor, and
    /// they only show unless told to apply.
    #[test]
    fn the_birdnet_pi_imports_are_run_and_exit_commands() {
        assert_eq!(
            dispatch_subcommand(&cli(&["--import-birdnet-pi-conf", "/home/pi/BirdNET-Pi"])),
            Action::ImportBirdnetPiConf
        );
        assert_eq!(
            dispatch_subcommand(&cli(&["--import-birdnet-pi-clips", "/home/pi/BirdSongs"])),
            Action::ImportBirdnetPiClips
        );
        assert_eq!(
            dispatch_subcommand(&cli(&["--import-birdnet-pi-conf", "/x", "--doctor"])),
            Action::ImportBirdnetPiConf
        );
        let parsed = cli(&["--import-birdnet-pi-conf", "/x"]);
        assert!(!parsed.apply_import, "the default is to look");
        assert_eq!(parsed.clips_mode, "copy");
        assert!(cli(&["--import-birdnet-pi-conf", "/x", "--apply-import"]).apply_import);
    }

    /// The dry-run must not be reachable only by an operator who happens not to
    /// have passed `--doctor` as well: asking what a migration would do and
    /// getting a diagnostic instead is the kind of surprise that gets an
    /// upgrade run blind.
    #[test]
    fn migration_report_takes_precedence_over_the_doctor() {
        assert_eq!(
            dispatch_subcommand(&cli(&["--migration-report", "--doctor"])),
            Action::MigrationReport
        );
    }

    #[test]
    fn backup_db_takes_precedence_over_refresh_extension() {
        assert_eq!(
            dispatch_subcommand(&cli(&["--backup-db", "--refresh-extension"])),
            Action::BackupDb
        );
    }

    #[test]
    fn refresh_extension_takes_precedence_over_doctor() {
        // `--refresh-extension` is a run-and-exit maintenance command, so it
        // short-circuits before the doctor preflight just like the DB commands.
        assert_eq!(
            dispatch_subcommand(&cli(&["--refresh-extension", "--doctor"])),
            Action::RefreshExtension
        );
    }

    #[test]
    fn doctor_flag_selects_text_format() {
        assert_eq!(
            dispatch_subcommand(&cli(&["--doctor"])),
            Action::Doctor(doctor::Format::Text)
        );
    }

    #[test]
    fn fix_flag_implies_doctor_text() {
        // `--fix` runs repairs then the diagnostic, so on its own it selects the
        // human-readable doctor rather than falling through to the server.
        assert_eq!(
            dispatch_subcommand(&cli(&["--fix"])),
            Action::Doctor(doctor::Format::Text)
        );
    }

    #[test]
    fn fix_with_doctor_json_keeps_json_format() {
        assert_eq!(
            dispatch_subcommand(&cli(&["--fix", "--doctor-json"])),
            Action::Doctor(doctor::Format::Json)
        );
    }

    #[test]
    fn preflight_alias_selects_doctor_text() {
        // `--preflight` is a visible alias for `--doctor`; it must take the
        // same path.
        assert_eq!(
            dispatch_subcommand(&cli(&["--preflight"])),
            Action::Doctor(doctor::Format::Text)
        );
    }

    #[test]
    fn doctor_json_flag_selects_json_format() {
        assert_eq!(
            dispatch_subcommand(&cli(&["--doctor-json"])),
            Action::Doctor(doctor::Format::Json)
        );
    }

    #[test]
    fn doctor_json_wins_format_when_both_doctor_flags_set() {
        // Both `--doctor` and `--doctor-json`: JSON wins so a script that
        // passes both still gets machine-readable output.
        assert_eq!(
            dispatch_subcommand(&cli(&["--doctor", "--doctor-json"])),
            Action::Doctor(doctor::Format::Json)
        );
    }

    #[test]
    fn check_db_takes_precedence_over_backup_db() {
        assert_eq!(
            dispatch_subcommand(&cli(&["--check-db", "--backup-db"])),
            Action::CheckDb
        );
    }

    #[test]
    fn check_db_takes_precedence_over_doctor() {
        // `--check-db` short-circuits before the doctor preflight is even
        // considered: the integrity check runs and the process exits.
        assert_eq!(
            dispatch_subcommand(&cli(&["--check-db", "--doctor"])),
            Action::CheckDb
        );
    }

    #[test]
    fn backup_db_takes_precedence_over_doctor() {
        assert_eq!(
            dispatch_subcommand(&cli(&["--backup-db", "--doctor-json"])),
            Action::BackupDb
        );
    }

    #[test]
    fn web_only_alone_still_runs_the_server() {
        // `--web-only` is handled later inside the server path, not by the
        // subcommand dispatch — it must not divert away from RunServer.
        assert_eq!(
            dispatch_subcommand(&cli(&["--web-only"])),
            Action::RunServer
        );
    }

    /// A SIGHUP applies the log level the config file says now.
    #[test]
    fn a_sighup_applies_the_log_level_the_config_says_now() {
        let dir = tempfile::tempdir().unwrap();
        let conf = dir.path().join("birdnet.conf");
        let path = conf.to_str().unwrap();
        std::fs::write(&conf, "LOG_LEVEL=info\n").unwrap();
        let cli = cli(&["--config", path]);
        let (before, _) = super::reload_filter_spec(&cli, None);
        std::fs::write(&conf, "LOG_LEVEL=trace\n").unwrap();
        let (after, _) = super::reload_filter_spec(&cli, None);
        assert!(before.starts_with("info"), "{before}");
        assert!(
            after.starts_with("trace"),
            "the edited level was not applied: {after}"
        );

        // Counterparts: RUST_LOG from the start still wins, and a flag still
        // beats the file.
        assert_eq!(super::reload_filter_spec(&cli, Some("warn")).0, "warn");
        let flagged = self::cli(&["--config", path, "--log-level", "error"]);
        assert!(
            super::reload_filter_spec(&flagged, None)
                .0
                .starts_with("error")
        );
    }

    #[test]
    fn dispatch_subcommand_covers_remaining_maintenance_flags() {
        assert_eq!(
            dispatch_subcommand(&cli(&["--apply-config", "/tmp/new.conf"])),
            Action::ApplyConfig
        );
        assert_eq!(
            dispatch_subcommand(&cli(&["--verify-extension"])),
            Action::VerifyExtension
        );
        assert_eq!(
            dispatch_subcommand(&cli(&["--channel-report"])),
            Action::ChannelReport
        );
        assert_eq!(
            dispatch_subcommand(&cli(&["--rebuild-species-summary"])),
            Action::RebuildSpeciesSummary
        );
        assert_eq!(
            dispatch_subcommand(&cli(&["--decrypt-backup", "/tmp/backup.enc"])),
            Action::DecryptBackup
        );
        assert_eq!(
            dispatch_subcommand(&cli(&["--install-model", "birdnet-v301"])),
            Action::InstallModel
        );
        assert_eq!(
            dispatch_subcommand(&cli(&["--switch-classifier", "birdnet-v301"])),
            Action::SwitchClassifier
        );
        assert_eq!(
            dispatch_subcommand(&cli(&["--support-bundle", "/tmp/bundle.tar.gz"])),
            Action::SupportBundle
        );
    }

    #[test]
    fn load_startup_config_and_apply_station_defaults_handle_missing_clean_and_legacy_files() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("absent.conf");
        assert!(
            super::inspect_startup_config(
                &missing,
                birdnet_core::config::Config::load_from(&missing)
            )
            .is_none()
        );

        // Legacy BirdNET-Pi file triggers the >=5 unknown BirdNET-Pi keys hint path.
        let legacy = dir.path().join("legacy.conf");
        std::fs::write(
            &legacy,
            "EXTRACTION_LENGTH=15\n\
             REC_CARD=default\n\
             BIRDNET_SERVER=0\n\
             PURGE_DB_DAYS=30\n\
             CHANNELS=1\n\
             MODEL=birdnet-v24\n",
        )
        .unwrap();
        let cfg = super::inspect_startup_config(
            &legacy,
            birdnet_core::config::Config::load_from(&legacy),
        )
        .expect("legacy config loads");
        assert_eq!(cfg.get("MODEL"), Some("birdnet-v24"));

        // Non-server subcommand skips station defaults; server/doctor applies them cleanly.
        let mut check_cli = cli(&["--check-db"]);
        super::apply_station_defaults(&mut check_cli, Some(&cfg));
        assert!(check_cli.watch_dir.is_none());

        let mut server_cli = cli(&[]);
        super::apply_station_defaults(&mut server_cli, Some(&cfg));
        assert!(server_cli.watch_dir.is_some());
    }

    #[test]
    fn configured_model_label_prefers_model_path_over_legacy_model() {
        let with_path = birdnet_core::config::Config::parse(
            "MODEL_PATH=/models/birdnet-v3.onnx\nMODEL=legacy\n",
        )
        .unwrap();
        assert_eq!(
            super::configured_model_label(&with_path),
            "/models/birdnet-v3.onnx"
        );

        let legacy_only = birdnet_core::config::Config::parse("MODEL=birdnet-v24\n").unwrap();
        assert_eq!(super::configured_model_label(&legacy_only), "birdnet-v24");

        let empty = birdnet_core::config::Config::parse("LATITUDE=52.52\n").unwrap();
        assert_eq!(super::configured_model_label(&empty), "default");
    }
}
