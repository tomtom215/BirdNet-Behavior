//! Resolving credentials mounted as files (`BIRDNET_<KEY>_FILE`) at startup.
//!
//! The mechanism and its reasoning live in
//! [`birdnet_core::config::secret_file`]; this is the binary's half — the real
//! environment, the real filesystem, and the log lines an operator reads when a
//! mount is wrong.
//!
//! Reporting is the whole point of the log lines. A secret file that cannot be
//! read leaves the feature it configures silently off: no notifications, no
//! BirdWeather uploads, no heartbeat — and a station that is quiet because it
//! was told to be looks exactly like a station that is quiet because a mount
//! path had a typo.

use birdnet_core::config::Config;
use birdnet_core::config::secret_file::{SecretFileOutcome, SecretFiles, read_secret_file};

/// Resolve every `BIRDNET_<KEY>_FILE` variable into the configuration, logging
/// what happened to each.
///
/// Takes and returns the configuration because a station with no config file at
/// all may still mount secrets: in that case an empty [`Config`] is created to
/// hold them, and the rest of startup reads it exactly as it would a parsed
/// file.
#[must_use]
pub fn resolve_secret_files(config: Option<Config>) -> (Option<Config>, SecretFiles) {
    resolve_secret_files_with(config, &|name| std::env::var(name).ok(), &read_secret_file)
}

/// Testable core of [`resolve_secret_files`] with injectable env lookup and file
/// reader so all four [`SecretFileOutcome`] branches are verified without
/// mutating process-global environment variables (`unsafe_code = "forbid"`).
#[must_use]
fn resolve_secret_files_with<E, R>(
    config: Option<Config>,
    env: &E,
    read_file: &R,
) -> (Option<Config>, SecretFiles)
where
    E: Fn(&str) -> Option<String>,
    R: Fn(&str) -> Result<String, String>,
{
    // Nothing to do at all unless at least one of the variables is set, so the
    // overwhelmingly common case does not manufacture a Config.
    let any_set = birdnet_core::config::secret_file::file_env_names()
        .iter()
        .any(|name| env(name).is_some_and(|v| !v.trim().is_empty()));
    if !any_set {
        return (config, SecretFiles::default());
    }

    let mut config = config.unwrap_or_else(Config::empty);
    let report = config.resolve_secret_files(env, read_file);
    for outcome in &report.outcomes {
        match outcome {
            SecretFileOutcome::Loaded { key, path } => {
                // The path, never the value. This line exists so an operator
                // can confirm the mount took, and a log that quoted the secret
                // would defeat the whole feature.
                tracing::info!(key, path, "read a credential from a mounted file");
            }
            SecretFileOutcome::Unreadable { key, path, reason } => {
                tracing::error!(
                    key,
                    path,
                    reason,
                    "a credential file could not be read; the feature it configures will be \
                     off until this is fixed"
                );
            }
            SecretFileOutcome::Empty { key, path } => {
                tracing::error!(
                    key,
                    path,
                    "a credential file is empty; the feature it configures will be off. An \
                     empty secret is never what was meant — check the mount is populated"
                );
            }
            SecretFileOutcome::Ignored { key, path } => {
                tracing::warn!(
                    key,
                    path,
                    "both the value and a credential file were supplied; the value wins and \
                     the file was not read. Unset one of them"
                );
            }
        }
    }
    (Some(config), report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_file_env_vars_set_returns_none_config_unchanged() {
        let (cfg, report) = resolve_secret_files_with(None, &|_| None, &|_| unreachable!());
        assert!(cfg.is_none(), "must not manufacture an empty Config");
        assert!(report.outcomes.is_empty());
        assert!(report.resolved().is_empty());
    }

    #[test]
    fn resolves_loaded_empty_unreadable_and_ignored_outcomes() {
        let initial = Config::parse("MQTT_PASSWORD=already-inline\n").unwrap();
        let env = |name: &str| match name {
            "BIRDNET_BIRDWEATHER_TOKEN_FILE" => Some("/run/secrets/bw".to_owned()),
            "BIRDNET_APPRISE_URL_FILE" => Some("/run/secrets/empty".to_owned()),
            "BIRDNET_EBIRD_API_KEY_FILE" => Some("/run/secrets/missing".to_owned()),
            "BIRDNET_MQTT_PASSWORD_FILE" => Some("/run/secrets/pwd".to_owned()),
            _ => None,
        };
        let reader = |path: &str| match path {
            "/run/secrets/bw" => Ok("bw-secret-token\n".to_owned()),
            "/run/secrets/empty" => Ok("   \n".to_owned()),
            "/run/secrets/missing" => Err("No such file".to_owned()),
            _ => Ok("ignored".to_owned()),
        };

        let (cfg, report) = resolve_secret_files_with(Some(initial), &env, &reader);
        let cfg = cfg.expect("config present");
        assert_eq!(cfg.get("BIRDWEATHER_TOKEN"), Some("bw-secret-token"));
        assert_eq!(cfg.get("MQTT_PASSWORD"), Some("already-inline"));
        assert!(cfg.get("APPRISE_URL").is_none());
        assert!(cfg.get("EBIRD_API_KEY").is_none());

        assert!(report.outcomes.iter().any(|o| matches!(
            o,
            SecretFileOutcome::Loaded { key, .. } if key == "BIRDWEATHER_TOKEN"
        )));
        assert!(report.outcomes.iter().any(|o| matches!(
            o,
            SecretFileOutcome::Empty { key, .. } if key == "APPRISE_URL"
        )));
        assert!(report.outcomes.iter().any(|o| matches!(
            o,
            SecretFileOutcome::Unreadable { key, .. } if key == "EBIRD_API_KEY"
        )));
        assert!(report.outcomes.iter().any(|o| matches!(
            o,
            SecretFileOutcome::Ignored { key, .. } if key == "MQTT_PASSWORD"
        )));
    }

    #[test]
    fn manufactures_config_when_none_provided_but_secret_file_is_set() {
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("token");
        std::fs::write(&secret, "mounted-real-file\n").unwrap();
        let path_str = secret.display().to_string();

        let (cfg, report) = resolve_secret_files_with(
            None,
            &|name| (name == "BIRDNET_BIRDWEATHER_TOKEN_FILE").then(|| path_str.clone()),
            &read_secret_file,
        );
        let cfg = cfg.expect("config created from secret file");
        assert_eq!(cfg.get("BIRDWEATHER_TOKEN"), Some("mounted-real-file"));
        assert!(report.resolved().contains(&"BIRDWEATHER_TOKEN"));
    }
}
