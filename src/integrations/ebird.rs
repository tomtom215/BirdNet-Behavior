//! eBird recent-observations poll (`G-27`).
//!
//! Asks eBird once every `REFRESH_INTERVAL` what other people have reported
//! near the station, caches the answer to disk, and publishes it into
//! [`AppState`] where the suspect-species report and the detection detail page
//! consult it.
//!
//! # Off unless a key is configured
//!
//! There is no enable flag. eBird requires an API key for every endpoint, so a
//! station without `EBIRD_API_KEY` cannot reach the service and never tries —
//! [`birdnet_integrations::ebird::resolve`] returns `Ok(None)` and nothing is
//! spawned. That is the default state of a fresh install, and it phones nobody.
//!
//! The key is read the way every other credential is, so
//! `BIRDNET_EBIRD_API_KEY_FILE` mounts it from a file — see
//! `birdnet_core::config::secret_file`. Nothing here logs it.
//!
//! # The cache is read before the first fetch
//!
//! A station restarting at 03:00 should not have to wait for a round trip
//! before its pages can say anything. The cached snapshot is loaded and
//! published first, and only then does the loop fetch. A fetch that fails
//! leaves the published snapshot exactly as it was, so an offline station
//! keeps the last answer it got rather than losing the feature — the pages
//! label an old answer as old rather than hiding it.

use birdnet_core::config::Config;
use birdnet_integrations::ebird;
use birdnet_web::state::AppState;

/// The eBird configuration this station runs with: `Ok(None)` without a key,
/// `Err` when a key is set but the rest cannot be used. Shared by the poll and
/// by the "test the eBird key" button, so the button tests what the poll uses.
pub(super) fn resolve_settings(
    config: Option<&Config>,
) -> Result<Option<ebird::Settings>, ebird::EbirdError> {
    // Each key is read as a literal `config.get("KEY")` rather than through a
    // helper closure: `tests/every_config_key_is_known.rs` finds reads by their
    // shape, and a closure hides the name from it.
    ebird::resolve(
        config.and_then(|c| c.get("EBIRD_API_KEY")),
        config.and_then(|c| c.get("EBIRD_REGION")),
        config.and_then(|c| c.get("EBIRD_DIST_KM")),
        config.and_then(|c| c.get("EBIRD_BACK_DAYS")),
        resolve_lat(config),
        resolve_lon(config),
    )
}

/// Spawn the eBird poll when an API key is configured and there is somewhere
/// to ask about.
///
/// Returns the spawned task's handle when active, and `None` when no API key
/// is set (the default) or when the configuration cannot be used.
pub fn spawn_ebird_poll(
    config: Option<&Config>,
    state: AppState,
) -> Option<tokio::task::JoinHandle<()>> {
    let settings = match resolve_settings(config) {
        Ok(Some(settings)) => settings,
        Ok(None) => {
            tracing::debug!("eBird corroboration off (no EBIRD_API_KEY)");
            return None;
        }
        Err(e) => {
            // Named rather than swallowed: the operator supplied a key, so
            // they asked for this, and a silently dead integration looks
            // exactly like one that is working and finding nothing.
            tracing::warn!(error = %e, "eBird is configured but not usable; corroboration off");
            return None;
        }
    };

    let base = std::env::var("BNB_EBIRD_BASE_URL")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());

    let client = match ebird::Client::new(settings.api_key.clone(), base) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, "eBird client init failed; corroboration off");
            return None;
        }
    };

    // Next to the database, which is the station's own data directory.
    let cache = ebird::cache_path(
        state
            .db_path()
            .parent()
            .unwrap_or_else(|| std::path::Path::new(".")),
    );

    tracing::info!(
        scope = %settings.scope.label(),
        back_days = settings.back_days,
        interval_secs = ebird::REFRESH_INTERVAL.as_secs(),
        "eBird corroboration enabled"
    );

    Some(tokio::spawn(async move {
        poll_loop(client, settings, cache, state, ebird::REFRESH_INTERVAL).await;
    }))
}

/// Publish the cached snapshot, then refresh it on `interval` forever.
async fn poll_loop(
    client: ebird::Client,
    settings: ebird::Settings,
    cache: std::path::PathBuf,
    state: AppState,
    interval: std::time::Duration,
) {
    load_cached_snapshot(&cache, &settings.scope, &state).await;
    loop {
        fetch_and_publish(&client, &settings, &cache, &state).await;
        tokio::time::sleep(interval).await;
    }
}

/// Load any on-disk cached eBird snapshot and publish it when it still covers
/// the station's current scope.
async fn load_cached_snapshot(cache: &std::path::Path, scope: &ebird::Scope, state: &AppState) {
    // A snapshot taken for a different scope answers the wrong question, so
    // it is discarded rather than shown: an operator who moved the station or
    // changed the region would otherwise see corroboration from where it used
    // to be.
    let cached = {
        let path = cache.to_path_buf();
        tokio::task::spawn_blocking(move || ebird::load(&path))
            .await
            .ok()
            .flatten()
    };
    match cached {
        Some(snapshot) if snapshot.covers(scope) => {
            tracing::info!(
                species = snapshot.len(),
                age_secs = snapshot.age_secs(ebird::now_unix()),
                "eBird: serving the cached snapshot until the first fetch"
            );
            state.set_nearby(snapshot);
        }
        Some(_) => {
            tracing::info!("eBird: the cached snapshot is for a different area; ignoring it");
        }
        None => {}
    }
}

/// Fetch one eBird snapshot, persist it to disk (best-effort), and publish it
/// into `state`. Errors leave any previously published snapshot intact.
async fn fetch_and_publish(
    client: &ebird::Client,
    settings: &ebird::Settings,
    cache: &std::path::Path,
    state: &AppState,
) {
    match client
        .recent(&settings.scope, settings.back_days, ebird::now_unix())
        .await
    {
        Ok(snapshot) => {
            let species = snapshot.len();
            let path = cache.to_path_buf();
            let to_store = snapshot.clone();
            let stored = tokio::task::spawn_blocking(move || ebird::store(&path, &to_store))
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r.map_err(|e| e.to_string()));
            if let Err(e) = stored {
                // Not fatal: the snapshot is still published, it just will
                // not survive a restart.
                tracing::warn!(error = %e, "eBird snapshot could not be cached");
            }
            state.set_nearby(snapshot);
            tracing::debug!(species, "eBird snapshot refreshed");
        }
        // A refused key never fixes itself, so it is an error rather than
        // a warning and it names the setting to change. Everything else is
        // worth retrying, and the published snapshot stays published —
        // this is the offline case the disk cache exists for.
        Err(e @ ebird::EbirdError::Unauthorized(_)) => {
            tracing::error!(
                error = %e,
                "eBird will keep refusing this key until it is corrected; \
                 corroboration will stay empty"
            );
        }
        Err(e) => {
            tracing::warn!(error = %e, "eBird fetch failed; keeping the last snapshot");
        }
    }
}

/// The station's latitude, from the environment or the config file.
///
/// The same resolution order the weather poll uses, for the same reason: an
/// operator who set the coordinates once should not have to set them again.
fn resolve_lat(config: Option<&Config>) -> Option<f64> {
    resolve_decimal_env("BNB_STATION_LAT")
        .or_else(|| config.and_then(|cfg| cfg.get_parsed::<f64>("LATITUDE").ok()))
}

/// The station's longitude, from the environment or the config file.
fn resolve_lon(config: Option<&Config>) -> Option<f64> {
    resolve_decimal_env("BNB_STATION_LON")
        .or_else(|| config.and_then(|cfg| cfg.get_parsed::<f64>("LONGITUDE").ok()))
}

/// Read a decimal from the environment, tolerating a `,` decimal separator.
fn resolve_decimal_env(key: &str) -> Option<f64> {
    std::env::var(key)
        .ok()
        .and_then(|raw| birdnet_core::config::locale::parse_decimal(&raw).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integrations::test_support::config_with;

    fn stub_http(status: &'static str, body: &'static str) -> String {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { return };
                let mut buf = [0_u8; 4096];
                let _ = s.read(&mut buf);
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(reply.as_bytes());
            }
        });
        format!("http://{addr}")
    }

    #[test]
    fn spawn_ebird_poll_returns_none_without_key_or_when_unusable() {
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::new(dir.path().join("birds.db")).unwrap();
        assert!(spawn_ebird_poll(None, state.clone()).is_none());
        let no_coords = config_with(&[("EBIRD_API_KEY", "test-key")]);
        assert!(spawn_ebird_poll(Some(&no_coords), state).is_none());
    }

    #[tokio::test]
    async fn ebird_fetch_publishes_caches_and_preserves_snapshot_on_errors() {
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::new(dir.path().join("birds.db")).unwrap();
        let cache = ebird::cache_path(dir.path());
        let cfg = config_with(&[
            ("EBIRD_API_KEY", "test-key"),
            ("LATITUDE", "52.52"),
            ("LONGITUDE", "13.40"),
            ("EBIRD_DIST_KM", "25"),
            ("EBIRD_BACK_DAYS", "7"),
        ]);
        let settings = resolve_settings(Some(&cfg)).unwrap().unwrap();

        // Missing cache is a quiet no-op.
        load_cached_snapshot(&cache, &settings.scope, &state).await;
        assert!(state.nearby().is_none());

        // 200 OK publishes and writes the disk cache.
        let body =
            r#"[{"sciName":"Pica pica","comName":"Eurasian Magpie","obsDt":"2026-10-20 08:00"}]"#;
        let ok_client =
            ebird::Client::new(settings.api_key.clone(), Some(stub_http("200 OK", body))).unwrap();
        fetch_and_publish(&ok_client, &settings, &cache, &state).await;
        assert_eq!(state.nearby().expect("published").len(), 1);
        assert!(cache.exists(), "snapshot written to disk cache");

        // Fresh state reloads the matching cache immediately; mismatched scope ignores it.
        let state2 = AppState::new(dir.path().join("birds2.db")).unwrap();
        load_cached_snapshot(&cache, &settings.scope, &state2).await;
        assert_eq!(state2.nearby().expect("loaded from cache").len(), 1);

        let other_cfg = config_with(&[("EBIRD_API_KEY", "test-key"), ("EBIRD_REGION", "US-NY")]);
        let other_settings = resolve_settings(Some(&other_cfg)).unwrap().unwrap();
        let state3 = AppState::new(dir.path().join("birds3.db")).unwrap();
        load_cached_snapshot(&cache, &other_settings.scope, &state3).await;
        assert!(
            state3.nearby().is_none(),
            "cache for a different scope must be ignored"
        );

        // 401 and 503 preserve the previously published snapshot.
        let unauth = ebird::Client::new(
            settings.api_key.clone(),
            Some(stub_http("401 Unauthorized", "{}")),
        )
        .unwrap();
        fetch_and_publish(&unauth, &settings, &cache, &state).await;
        assert_eq!(state.nearby().expect("kept after 401").len(), 1);

        let err503 = ebird::Client::new(
            settings.api_key.clone(),
            Some(stub_http("503 Service Unavailable", "")),
        )
        .unwrap();
        fetch_and_publish(&err503, &settings, &cache, &state).await;
        assert_eq!(state.nearby().expect("kept after 503").len(), 1);
    }
}
