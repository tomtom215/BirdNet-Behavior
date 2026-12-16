//! BirdNET-Pi configuration parser.
//!
//! Parses `/etc/birdnet/birdnet.conf`, an INI-style file without section headers
//! where values may be wrapped in PHP-style double quotes.
//!
//! Equivalent to Python's `PHPConfigParser` in `scripts/utils/helpers.py`.
//!
//! The [`validate`] submodule provides range and shape checks for the parsed
//! values so misconfiguration surfaces at startup instead of at first use.
//!
//! The [`secret_file`] submodule accepts a credential as the contents of a
//! file named by `BIRDNET_<KEY>_FILE`, which is how Docker and Kubernetes hand
//! a secret to a process without putting it in the environment.

pub mod known_keys;
pub mod locale;
pub mod redact;
pub mod secret_file;
pub mod validate;

use std::collections::HashMap;
use std::fmt;
use std::path::Path;

/// Default configuration file path.
pub const DEFAULT_CONFIG_PATH: &str = "/etc/birdnet/birdnet.conf";

/// Default minimum-confidence threshold for recording a detection.
///
/// The single source of truth shared by the detection daemon (the value it
/// enforces when no `CONFIDENCE` is configured), the admin settings form (the
/// value it displays) and the first-run onboarding wizard (the preset it
/// pre-selects), so they can never drift apart — a drift that previously let
/// the daemon record at 0.25 while the UI advertised 0.70.
///
/// BirdNET-Pi's own default (`CONFIDENCE=0.7`), so that a station nobody has
/// customised stores the rows BirdNET-Pi stores for the same audio: the whole
/// point of `docs/book/guides/parity.md`. It was 0.75 until a fresh install and
/// BirdNET-Pi were compared on the same recordings and the two disagreed about
/// borderline calls for no reason an owner could see. Operators who want
/// either extreme change it in one place: Settings → Detection, or the
/// wizard's Accuracy step.
pub const DEFAULT_CONFIDENCE_THRESHOLD: f32 = 0.70;

/// Default minimum-confidence threshold for BirdNET+ V3.0.1 Global 12K
/// (calibrated probability output, `birdnet_id`-keyed labels).
///
/// Empirically calibrated on real bird calls (0 dB, -12 dB, -24 dB, +10 dB
/// noisy), synthetic pink noise floors, human speech, and digital silence on
/// both full and pruned V3.0.1 FP16 models: sits cleanly above the pruned
/// silence ceiling (~0.253) and background false-positive floor (~0.223) while
/// preserving recall on distant/borderline calls that V2.4's 0.70 floor drops.
/// Applied only when `CONFIDENCE` is unset on a V3.0.1 station; existing V2.4
/// and V3.0-preview3 stations keep [`DEFAULT_CONFIDENCE_THRESHOLD`] (0.70).
pub const DEFAULT_V3_CONFIDENCE_THRESHOLD: f32 = 0.50;

/// Default detection sensitivity for probability-output models (V3.0 / V3.0.1).
///
/// `1.0` leaves the model's calibrated probabilities untouched (exact
/// pass-through identity, matching upstream `birdnet-team/birdnet`).
pub const DEFAULT_V3_SENSITIVITY: f32 = 1.0;

/// Default species-occurrence filter threshold for BirdNET V2.4's range filter
/// and legacy Geomodel V3.0 (`SF_THRESH=0.03`, BirdNET-Pi parity).
pub const DEFAULT_SF_THRESH: f32 = 0.03;

/// Default species-occurrence filter threshold for BirdNET+ Geomodel V4.0.
///
/// `0.10` matches upstream Geomodel V4.0's documented encounter-rate scale
/// (~0.3% of eBird checklists; empirically yields 136–221 seasonal species
/// across London, Berlin, Ithaca NY, and Tokyo). Applied only when `SF_THRESH`
/// is unset on a `birdnet_id`-keyed Geomodel V4.0 station; existing V2.4 and
/// legacy Geomodel V3.0 stations keep [`DEFAULT_SF_THRESH`] (`0.03`).
pub const DEFAULT_GEOMODEL_V4_SF_THRESH: f32 = 0.10;

/// Return the default confidence threshold for a station whose primary labels
/// are (or are not) BirdNET+ V3.0.1 (`birdnet_id`-keyed).
#[must_use]
pub const fn default_confidence_for_v301(is_v301: bool) -> f32 {
    if is_v301 {
        DEFAULT_V3_CONFIDENCE_THRESHOLD
    } else {
        DEFAULT_CONFIDENCE_THRESHOLD
    }
}

/// Return the default `SENSITIVITY` for a classifier given whether it emits
/// calibrated probabilities (`OutputScale::Probability`, i.e. V3.0 / V3.0.1)
/// or raw logits (`OutputScale::Logit`, i.e. BirdNET V2.4).
#[must_use]
pub const fn default_sensitivity_for_probability_model(is_probability: bool) -> f32 {
    if is_probability {
        DEFAULT_V3_SENSITIVITY
    } else {
        DEFAULT_SENSITIVITY
    }
}

/// Return the default `SF_THRESH` for a station whose occurrence filter is (or
/// is not) BirdNET+ Geomodel V4.0 (`birdnet_id`-keyed).
#[must_use]
pub const fn default_sf_thresh_for_geomodel_v4(is_geomodel_v4: bool) -> f32 {
    if is_geomodel_v4 {
        DEFAULT_GEOMODEL_V4_SF_THRESH
    } else {
        DEFAULT_SF_THRESH
    }
}

/// Default notification trigger: `new-species`, a species seen five times or
/// fewer in the last seven days.
///
/// One value for the three places that used to carry their own (OOB-12): the
/// daemon's `--notify-trigger` default, the settings form's fallback, and the
/// setup wizard's preselected card, which it labels "recommended". The first
/// two said `each` while the wizard recommended `new-species`, so a station
/// set up by the installer (which skips the wizard) that later added a
/// notification channel under Settings was sent every detection, the mode the
/// wizard itself describes as hundreds a day at a busy feeder.
///
/// It applies to every station with no `notify_trigger` row and no
/// `APPRISE_TRIGGER` line, because nothing writes the default into the
/// settings table: the seed at first start copies only a value the config
/// file carries, and the settings page does not save a field left at what it
/// showed.
pub const DEFAULT_NOTIFY_TRIGGER: &str = "new-species";

/// Default human-sound privacy rank: ten.
///
/// A window is suppressed, with the windows either side of it, when a human
/// class is among the model's ten highest-scoring classes. That is BirdNET-Pi's
/// own rule at its own default (`PRIVACY_THRESHOLD=0` gives
/// `human_cutoff = max(10, …) = 10`), so a station nobody has customised
/// neither stores nor keeps a clip of a conversation near its microphone, as
/// BirdNET-Pi's does not. `0` turns the rule off. See
/// [`crate::detection::privacy`].
pub const DEFAULT_PRIVACY_RANK: usize = 10;

/// Default human-sound privacy rank for BirdNET+ V3.0.1 (`0` = rank rule off).
///
/// Measured live on Raspberry Pi 4B outdoor daytime audio with `birdnet-v3.onnx`
/// (FP16, 11 725 calibrated classes): `Homo sapiens` carries an ambient prior of
/// ~0.004–0.012 even with no human speaking, which places it in ranks 4–9 whenever
/// fewer than ten birds vocalise in a window. Applying V2.4's top-10 rank rule to
/// V3.0.1 therefore masked ~99% of outdoor audio. V3.0.1 protects human-voice
/// privacy via [`DEFAULT_V3_PRIVACY_THRESHOLD`] (calibrated probability) instead;
/// operators can still opt into an explicit `PRIVACY_RANK` if desired.
pub const DEFAULT_V3_PRIVACY_RANK: usize = 0;

/// Default human-sound privacy confidence threshold for BirdNET+ V3.0.1 (`0.04`).
///
/// Empirically calibrated on Raspberry Pi 4B outdoor audio (`460` 3-second
/// chunks across wild birds and 15 ambient segments, plus preserved distant
/// speech segments): pure bird and ambient `Homo sapiens` scores stay at
/// `p50 = 0.0003`, `p95 = 0.0035`, `max = 0.0104` (`0.00%` false-positive rate
/// at `0.04`), while genuine outdoor speech reaches `0.044–0.080` and now
/// suppresses the window and its neighbours.
pub const DEFAULT_V3_PRIVACY_THRESHOLD: f32 = 0.04;

/// Default ONNX Runtime intra-op thread count per classifier session (`2`).
///
/// Benchmarked on Raspberry Pi 4B across `num_threads ∈ {1, 2, 3, 4}`: `2`
/// achieves `3.62–3.70×` real-time (`812–828 ms / 3 s` window) at `52.4%` duty
/// CPU with `0.0 MiB` RAM penalty while leaving two cores free for capture,
/// web, and DuckDB.
pub const DEFAULT_INFERENCE_THREADS: usize = 2;

/// Default maximum chunks combined per batched ONNX Runtime forward pass (`2`).
///
/// Benchmarked on Raspberry Pi 4B across `max_batch_size ∈ {1, 2, 4}`: `2`
/// improves throughput (`-2.0%` at `2` threads, `-25.9%` at `3` threads) with
/// `0.0 MiB` additional `VmRSS`/`VmHWM` and exact (`< 1e-6`) score parity;
/// operators can raise up to [`crate::inference::model::MAX_INFERENCE_BATCH_SIZE`]
/// (`4`) via `INFERENCE_BATCH_SIZE`.
pub const DEFAULT_INFERENCE_BATCH_SIZE: usize = 2;

/// How non-avian biological detections (`Mammalia`, `Amphibia`, `Insecta`,
/// `Reptilia`, …) are handled by the detection processor (`NON_AVIAN_POLICY`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NonAvianPolicy {
    /// Store non-avian wildlife detections in the dedicated
    /// `wildlife_detections` table (default), keeping `detections` 100% pure
    /// `Aves`.
    #[default]
    Separate,
    /// Drop all non-avian biological detections instead of recording them.
    Drop,
}

impl NonAvianPolicy {
    /// Canonical lowercase configuration token.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Separate => "separate",
            Self::Drop => "drop",
        }
    }
}

/// Resolved operator policy for non-avian wildlife classes
/// (`NON_AVIAN_POLICY` + `NON_AVIAN_TAXA`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NonAvianConfig {
    /// Whether non-avian biological detections are stored in
    /// `wildlife_detections` (`Separate`) or dropped (`Drop`).
    pub policy: NonAvianPolicy,
    /// Optional case-insensitive allowlist of non-avian biological classes to
    /// store when `policy == Separate` (e.g. `["Amphibia", "Insecta"]`).
    /// `None` means all biological non-avian classes (`NON_AVIAN_TAXA=all`).
    pub allowed_taxa: Option<Vec<String>>,
}

impl NonAvianConfig {
    /// Parse `NON_AVIAN_POLICY` and `NON_AVIAN_TAXA`, returning `(config,
    /// warnings)` so typos surface loudly while falling back to the safe
    /// `separate` + `all` default.
    #[must_use]
    pub fn from_raw(policy_raw: Option<&str>, taxa_raw: Option<&str>) -> (Self, Vec<String>) {
        let mut warnings = Vec::new();
        let policy = match policy_raw.map(str::trim).filter(|s| !s.is_empty()) {
            None => NonAvianPolicy::Separate,
            Some(v) if v.eq_ignore_ascii_case("separate") => NonAvianPolicy::Separate,
            Some(v) if v.eq_ignore_ascii_case("drop") || v.eq_ignore_ascii_case("exclude") => {
                NonAvianPolicy::Drop
            }
            Some(other) => {
                warnings.push(format!(
                    "NON_AVIAN_POLICY={other:?} is not recognised (expected \"separate\" or \"drop\"); \
                     defaulting to \"separate\""
                ));
                NonAvianPolicy::Separate
            }
        };

        let allowed_taxa = match taxa_raw.map(str::trim).filter(|s| !s.is_empty()) {
            None => None,
            Some(v) if v.eq_ignore_ascii_case("all") || v == "*" => None,
            Some(v) if v.eq_ignore_ascii_case("none") => Some(Vec::new()),
            Some(list) => {
                let parsed: Vec<String> = list
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .collect();
                if parsed.is_empty() {
                    None
                } else {
                    Some(parsed)
                }
            }
        };

        (
            Self {
                policy,
                allowed_taxa,
            },
            warnings,
        )
    }

    /// Whether a detection in `taxon_group` (a non-avian biological class such
    /// as `"Mammalia"` or `"Amphibia"`) should be stored in
    /// `wildlife_detections`.
    #[must_use]
    pub fn should_store(&self, taxon_group: &str) -> bool {
        if self.policy == NonAvianPolicy::Drop {
            return false;
        }
        let tg = taxon_group.trim();
        if tg.is_empty() {
            return false;
        }
        self.allowed_taxa
            .as_ref()
            .is_none_or(|allowed| allowed.iter().any(|a| a.eq_ignore_ascii_case(tg)))
    }
}

/// Return the default `PRIVACY_RANK` for a station whose primary labels are (or
/// are not) BirdNET+ V3.0.1 (`birdnet_id`-keyed).
#[must_use]
pub const fn default_privacy_rank_for_v301(is_v301: bool) -> usize {
    if is_v301 {
        DEFAULT_V3_PRIVACY_RANK
    } else {
        DEFAULT_PRIVACY_RANK
    }
}

/// Return the default `PRIVACY_THRESHOLD` for a station whose primary labels are
/// (or are not) BirdNET+ V3.0.1 (`birdnet_id`-keyed).
#[must_use]
pub const fn default_privacy_threshold_for_v301(is_v301: bool) -> f32 {
    if is_v301 {
        DEFAULT_V3_PRIVACY_THRESHOLD
    } else {
        0.0
    }
}

/// Default detection sensitivity: BirdNET-Pi's default value.
///
/// The value (1.25, BirdNET-Pi's `scripts/install_config.sh`) and its meaning:
/// on a logit-output (V2.4) model it becomes a sigmoid slope of
/// `clamp(2 − value, 0.5, 1.5)`, as in BirdNET-Pi (see
/// `inference::model::logit_slope`).
///
/// Like [`DEFAULT_CONFIDENCE_THRESHOLD`], this is shared by the daemon and the
/// settings form so they cannot drift. BirdNET+ V3.0.1 defaults to
/// [`DEFAULT_V3_SENSITIVITY`] (`1.0`, calibrated probabilities untouched; other
/// values apply upstream BirdNET's logit-bias shift), while BirdNET V2.4 keeps
/// BirdNET-Pi's `1.25` (inverted sigmoid slope).
pub const DEFAULT_SENSITIVITY: f32 = 1.25;

/// Parsed BirdNET-Pi configuration.
#[derive(Debug, Clone)]
pub struct Config {
    values: HashMap<String, String>,
}

/// Configuration parsing errors.
#[derive(Debug)]
pub enum ConfigError {
    /// Config file not found.
    NotFound(String),
    /// Permission denied reading config.
    Permission(String),
    /// Config file has invalid syntax.
    Parse(String),
    /// Required key missing.
    MissingKey(String),
    /// Value cannot be parsed as expected type.
    InvalidValue {
        /// Configuration key whose value was invalid.
        key: String,
        /// Human-readable description of why the value was rejected.
        message: String,
    },
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(path) => write!(f, "config not found: {path}"),
            Self::Permission(path) => write!(f, "permission denied: {path}"),
            Self::Parse(msg) => write!(f, "parse error: {msg}"),
            Self::MissingKey(key) => write!(f, "missing required key: {key}"),
            Self::InvalidValue { key, message } => {
                write!(f, "invalid value for '{key}': {message}")
            }
        }
    }
}

impl std::error::Error for ConfigError {}

/// A key present in the file that no reader asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownKey {
    /// The key as written.
    pub key: String,
    /// The known key it is closest to, when one is close enough to suggest.
    pub did_you_mean: Option<&'static str>,
    /// What BirdNET-Pi's key of this name is here, when it is one of BirdNET-Pi's.
    /// Takes the place of a spelling suggestion: a key that is both a near miss
    /// of one of ours and a different BirdNET-Pi setting is the second.
    pub birdnet_pi: Option<&'static known_keys::PiEquivalent>,
}

impl UnknownKey {
    /// What to do about it, in a sentence: the key to use, the place to set it,
    /// or the plain statement that there is nothing to do.
    #[must_use]
    pub fn remedy(&self) -> String {
        use known_keys::PiEquivalent;
        match (self.birdnet_pi, self.did_you_mean) {
            (Some(PiEquivalent::Renamed { ours, note }), _) => {
                with_note(format!("rename it to {ours}"), note)
            }
            (Some(PiEquivalent::Setting { name, note }), _) => with_note(
                format!(
                    "set `{name}` on the Settings page, or import this file under Station, Data"
                ),
                note,
            ),
            (Some(PiEquivalent::None { reason }), _) => {
                format!("it has no equivalent here: {reason}")
            }
            (None, Some(meant)) => format!("rename it to {meant}"),
            (None, None) => {
                "remove the line, or check the key against the configuration reference".to_owned()
            }
        }
    }
}

fn with_note(text: String, note: &str) -> String {
    if note.is_empty() {
        text
    } else {
        format!("{text} ({note})")
    }
}

impl fmt::Display for UnknownKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} is not a setting this station reads", self.key)?;
        match (self.birdnet_pi, self.did_you_mean) {
            (Some(_), _) => write!(f, "; it is a BirdNET-Pi key: {}", self.remedy())?,
            (None, Some(meant)) => write!(f, "; did you mean {meant}?")?,
            (None, None) => {}
        }
        Ok(())
    }
}

impl Config {
    /// Create an empty configuration with no entries.
    ///
    /// Used when no config file exists on disk but settings still need to be
    /// supplied at runtime (e.g. overlaid from the admin settings database on a
    /// fresh install that was configured entirely through the web UI).
    #[must_use]
    pub fn empty() -> Self {
        Self {
            values: HashMap::new(),
        }
    }

    /// Insert or overwrite a single key/value pair.
    ///
    /// This is how runtime overrides (from the admin settings database) are
    /// layered on top of the file-based config: the caller maps a UI setting to
    /// its config key and calls `set`, and the new value wins over anything
    /// parsed from `/etc/birdnet/birdnet.conf`.
    pub fn set(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.values.insert(key.into(), value.into());
    }

    /// Load configuration from the default path.
    ///
    /// # Errors
    ///
    /// Returns `ConfigError` if the file is missing, unreadable, or malformed.
    pub fn load() -> Result<Self, ConfigError> {
        Self::load_from(Path::new(DEFAULT_CONFIG_PATH))
    }

    /// Load configuration from a specific file path.
    ///
    /// The file format is key=value pairs (one per line), where values may
    /// be wrapped in double quotes (PHP-style). Lines starting with `#` are
    /// comments. Empty lines are ignored.
    ///
    /// # Errors
    ///
    /// Returns `ConfigError` if the file is missing, unreadable, or malformed.
    pub fn load_from(path: &Path) -> Result<Self, ConfigError> {
        let content = std::fs::read_to_string(path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => ConfigError::NotFound(path.display().to_string()),
            std::io::ErrorKind::PermissionDenied => {
                ConfigError::Permission(path.display().to_string())
            }
            _ => ConfigError::Parse(e.to_string()),
        })?;

        Self::parse(&content)
    }

    /// Parse configuration from a string.
    ///
    /// # Errors
    ///
    /// Returns `ConfigError::Parse` if the content is malformed.
    pub fn parse(content: &str) -> Result<Self, ConfigError> {
        let mut values = HashMap::new();
        // A UTF-8 byte-order mark (Windows editors write one) is not
        // whitespace to `trim`, and would otherwise become part of the first
        // key, which then answers to no name anything reads.
        let content = content.strip_prefix('\u{feff}').unwrap_or(content);

        for (line_num, line) in content.lines().enumerate() {
            let line = line.trim();

            // Skip empty lines and comments
            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            // Skip lines that don't look like assignments
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };

            let key = key.trim().to_string();
            if key.is_empty() {
                return Err(ConfigError::Parse(format!(
                    "empty key on line {}",
                    line_num + 1
                )));
            }

            values.insert(key, parse_value(value));
        }

        // BirdNET-Pi's name for the length of each recording chunk. This
        // station calls it `SEGMENT_DURATION`; a `birdnet.conf` carried over
        // from BirdNET-Pi says `RECORDING_LENGTH`, and used to be range-checked
        // and then ignored, so a Pi recording 30-second chunks became a station
        // recording 15-second ones with a clean `--doctor`. The new name wins
        // when both are present and non-blank.
        let blank = |v: Option<&String>| v.is_none_or(|v| v.trim().is_empty());
        if blank(values.get("SEGMENT_DURATION"))
            && let Some(length) = values
                .get("RECORDING_LENGTH")
                .filter(|v| !v.trim().is_empty())
        {
            let length = length.clone();
            values.insert("SEGMENT_DURATION".to_owned(), length);
        }

        Ok(Self { values })
    }

    /// Get a string value by key.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.values.get(key).map(String::as_str)
    }

    /// Get a required string value, returning `ConfigError::MissingKey` if absent.
    ///
    /// # Errors
    ///
    /// Returns `ConfigError::MissingKey` if the key is not present.
    pub fn require(&self, key: &str) -> Result<&str, ConfigError> {
        self.get(key)
            .ok_or_else(|| ConfigError::MissingKey(key.into()))
    }

    /// Get a value parsed as the specified type.
    ///
    /// # Errors
    ///
    /// Returns `ConfigError::MissingKey` if absent, `ConfigError::InvalidValue` if
    /// the value cannot be parsed.
    pub fn get_parsed<T: std::str::FromStr>(&self, key: &str) -> Result<T, ConfigError>
    where
        T::Err: fmt::Display,
    {
        let value = self.require(key)?;
        value
            .parse::<T>()
            // A decimal comma (`52,52`), which `validate()` accepts through the
            // same `locale::normalize_decimal`. Without this the file passed
            // `--doctor` and the number was then silently not read.
            .or_else(|e| {
                let normalised = locale::normalize_decimal(value);
                if normalised == value.trim() {
                    Err(e)
                } else {
                    normalised.parse::<T>().map_err(|_| e)
                }
            })
            .map_err(|e| ConfigError::InvalidValue {
                key: key.into(),
                message: e.to_string(),
            })
    }

    /// Get a value with a default if the key is missing.
    pub fn get_or(&self, key: &str, default: &str) -> String {
        self.get(key).unwrap_or(default).to_string()
    }

    /// The keys in this configuration that nothing reads, each with the
    /// known key it was most likely meant to be. Sorted by key.
    ///
    /// A typo'd key is parsed, stored and never asked for, so without this a
    /// misspelt setting silently keeps its default; see
    /// [`known_keys::KNOWN_CONFIG_KEYS`].
    #[must_use]
    pub fn unknown_keys(&self) -> Vec<UnknownKey> {
        let mut out: Vec<UnknownKey> = self
            .values
            .keys()
            .filter(|k| {
                !known_keys::is_known(k) && !known_keys::INSTALLER_KEYS.contains(&k.as_str())
            })
            .map(|k| UnknownKey {
                key: k.clone(),
                did_you_mean: known_keys::did_you_mean(k),
                birdnet_pi: known_keys::birdnet_pi_equivalent(k),
            })
            .collect();
        out.sort_by(|a, b| a.key.cmp(&b.key));
        out
    }

    /// Get all key-value pairs.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.values.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    /// Number of configuration entries.
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// Whether the configuration is empty.
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
}

/// One value from a `KEY=value` line, read the way `bash` — which BirdNET-Pi
/// sources this file with — would, as far as it matters here.
///
/// * `"…"` or `'…'`: the text between the quotes, verbatim, with anything
///   after the closing quote ignored if it is a `# comment`. A `#` inside the
///   quotes is data.
/// * Unquoted: everything up to a `#` that follows whitespace, trimmed. A `#`
///   with no whitespace before it is data (`ntfy://host/topic#frag`), and so
///   are spaces inside the value, which this reader has always kept.
///
/// A value whose quotes do not close, or have more than a comment after them,
/// is read as unquoted text.
fn parse_value(raw: &str) -> String {
    let raw = raw.trim();
    for quote in ['"', '\''] {
        if let Some(inner) = raw.strip_prefix(quote)
            && let Some(end) = inner.find(quote)
        {
            let rest = inner[end + 1..].trim_start();
            if rest.is_empty() || rest.starts_with('#') {
                return inner[..end].to_string();
            }
        }
    }
    let bytes = raw.as_bytes();
    let cut = (1..bytes.len())
        .find(|&i| bytes[i] == b'#' && bytes[i - 1].is_ascii_whitespace())
        .unwrap_or(bytes.len());
    raw[..cut].trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The keys the installer writes into every config it creates are not
    /// "unknown". `BIRDNET_LISTEN=` (read back by the installer on re-run) and
    /// `CADDY_USER=` (read from the environment by the sign-in form) drew an
    /// unknown-key warning on every start of every fresh install, and kept
    /// `--doctor` from ever exiting 0. A typo is still reported.
    #[test]
    fn the_installers_own_keys_are_not_unknown() {
        let c = Config::parse("BIRDNET_LISTEN=0.0.0.0:8502\nCADDY_USER=admin\nCONFIDENC=0.8\n")
            .expect("parses");
        let unknown: Vec<String> = c.unknown_keys().into_iter().map(|u| u.key).collect();
        assert_eq!(unknown, vec!["CONFIDENC".to_owned()]);
    }

    /// The installer's template documents each key on a commented-out line,
    /// with its range after a `#` on the same line. Uncommenting the key the
    /// obvious way used to keep the comment as part of the value:
    /// `CONFIDENCE=0.75          # 0.0–1.0, …` parsed as the whole tail,
    /// `validate()` rejected it, and the station fell back to its last-good
    /// configuration — or, with none, ran web-only and recorded nothing.
    /// `bash`, which BirdNET-Pi sources this file with, reads `0.75`.
    #[test]
    fn an_inline_comment_is_not_part_of_the_value() {
        let c = Config::parse(
            "CONFIDENCE=0.75          # 0.0–1.0, default 0.75\n\
             SENSITIVITY=1.25\t# V2.4 only\n\
             SITE_NAME=\"Back # garden\"   # quoted: the hash is data\n\
             CADDY_PWD='pa$$ word'  # single quotes, as bash reads them\n\
             APPRISE_URL=ntfy://host/topic#frag\n\
             LABEL=two words  # unquoted, spaces kept\n",
        )
        .expect("parse");
        assert_eq!(c.get("CONFIDENCE"), Some("0.75"));
        assert_eq!(c.get("SENSITIVITY"), Some("1.25"));
        assert_eq!(c.get("SITE_NAME"), Some("Back # garden"));
        assert_eq!(c.get("CADDY_PWD"), Some("pa$$ word"));
        // Counterpart: a `#` with no whitespace before it is data (a URL
        // fragment, a password), exactly as in bash.
        assert_eq!(c.get("APPRISE_URL"), Some("ntfy://host/topic#frag"));
        assert_eq!(c.get("LABEL"), Some("two words"));
    }

    /// `validate()` accepts a decimal comma (`LATITUDE=52,52`, and its own
    /// remediation text suggests one), so the runtime must read one too. It
    /// did not: every consumer used a plain `str::parse`, so a comma latitude
    /// passed `--doctor` and then silently switched off the occurrence filter,
    /// the solar schedule and the BirdWeather location, and `CONFIDENCE=0,9`
    /// quietly ran at the default 0.75.
    #[test]
    fn a_value_validate_accepts_is_a_value_the_runtime_reads() {
        let c = Config::parse("LATITUDE=52,52\nCONFIDENCE=0,9\nSEGMENT=15\n").expect("parse");
        assert!(
            super::validate::validate(&c)
                .iter()
                .all(|f| f.key != "LATITUDE" && f.key != "CONFIDENCE"),
            "validate() must accept the comma form for this gate to mean anything"
        );
        assert_eq!(c.get_parsed::<f64>("LATITUDE").ok(), Some(52.52));
        assert_eq!(c.get_parsed::<f32>("CONFIDENCE").ok(), Some(0.9));
        // Counterpart: integers are untouched, and a comma is not a way to
        // smuggle a fraction into one.
        assert_eq!(c.get_parsed::<u32>("SEGMENT").ok(), Some(15));
        let c = Config::parse("SEGMENT=1,5\n").expect("parse");
        assert!(c.get_parsed::<u32>("SEGMENT").is_err());
    }

    #[test]
    fn parse_basic_config() {
        let content = r#"
# BirdNET-Pi configuration
LATITUDE="42.3601"
LONGITUDE="-71.0589"
CONFIDENCE=0.7
RECORDING_LENGTH=15
MODEL=BirdNET_GLOBAL_6K_V2.4_Model_FP16
"#;
        let config = Config::parse(content).unwrap();
        assert_eq!(config.get("LATITUDE"), Some("42.3601"));
        assert_eq!(config.get("LONGITUDE"), Some("-71.0589"));
        assert_eq!(config.get("CONFIDENCE"), Some("0.7"));
        assert_eq!(config.get("RECORDING_LENGTH"), Some("15"));
        assert_eq!(
            config.get("MODEL"),
            Some("BirdNET_GLOBAL_6K_V2.4_Model_FP16")
        );
    }

    #[test]
    fn strip_php_quotes() {
        let content = "KEY1=\"value with quotes\"\nKEY2=value without quotes\nKEY3=\"\"\n";
        let config = Config::parse(content).unwrap();
        assert_eq!(config.get("KEY1"), Some("value with quotes"));
        assert_eq!(config.get("KEY2"), Some("value without quotes"));
        assert_eq!(config.get("KEY3"), Some(""));
    }

    #[test]
    fn skip_comments_and_empty_lines() {
        let content = "# comment\n\nKEY=value\n  # another comment\n";
        let config = Config::parse(content).unwrap();
        assert_eq!(config.len(), 1);
        assert_eq!(config.get("KEY"), Some("value"));
    }

    #[test]
    fn require_missing_key_returns_error() {
        let config = Config::parse("KEY=value").unwrap();
        assert!(config.require("MISSING").is_err());
    }

    /// A file saved by an editor that writes a UTF-8 byte-order mark (Windows
    /// Notepad does) must not have it glued to its first key: that key was
    /// read as `\u{feff}LATITUDE` and nothing asked for it by name found it.
    #[test]
    fn a_byte_order_mark_does_not_become_part_of_the_first_key() {
        let config = Config::parse("\u{feff}LATITUDE=52.5\nLONGITUDE=13.4\n").unwrap();
        assert_eq!(config.get("LATITUDE"), Some("52.5"));
        assert_eq!(config.get("LONGITUDE"), Some("13.4"));
    }

    #[test]
    fn get_parsed_integer() {
        let config = Config::parse("PORT=8502").unwrap();
        let port: u16 = config.get_parsed("PORT").unwrap();
        assert_eq!(port, 8502);
    }

    #[test]
    fn get_parsed_float() {
        let config = Config::parse("CONFIDENCE=0.7").unwrap();
        let conf: f64 = config.get_parsed("CONFIDENCE").unwrap();
        assert!((conf - 0.7).abs() < f64::EPSILON);
    }

    #[test]
    fn get_parsed_invalid_returns_error() {
        let config = Config::parse("PORT=not_a_number").unwrap();
        let result: Result<u16, _> = config.get_parsed("PORT");
        assert!(result.is_err());
    }

    #[test]
    fn load_nonexistent_returns_not_found() {
        let result = Config::load_from(Path::new("/nonexistent/birdnet.conf"));
        assert!(matches!(result, Err(ConfigError::NotFound(_))));
    }

    #[test]
    fn empty_config_has_no_entries() {
        let config = Config::empty();
        assert!(config.is_empty());
        assert_eq!(config.get("CONFIDENCE"), None);
    }

    #[test]
    fn set_inserts_new_key() {
        let mut config = Config::empty();
        config.set("CONFIDENCE", "0.7");
        assert_eq!(config.get("CONFIDENCE"), Some("0.7"));
    }

    #[test]
    fn set_overwrites_existing_key() {
        let mut config = Config::parse("CONFIDENCE=0.25").unwrap();
        config.set("CONFIDENCE", "0.8");
        // The override wins over the value parsed from the file.
        assert_eq!(config.get("CONFIDENCE"), Some("0.8"));
        assert!((config.get_parsed::<f32>("CONFIDENCE").unwrap() - 0.8).abs() < f32::EPSILON);
    }

    /// A BirdNET-Pi `birdnet.conf` sets the chunk length as `RECORDING_LENGTH`;
    /// it reaches the one reader of `SEGMENT_DURATION`, and an explicit
    /// `SEGMENT_DURATION` still wins.
    #[test]
    fn recording_length_is_read_as_the_segment_duration() {
        let c = Config::parse("RECORDING_LENGTH=30\n").unwrap();
        assert_eq!(c.get("SEGMENT_DURATION"), Some("30"));
        assert_eq!(c.get("RECORDING_LENGTH"), Some("30"));
        let both = Config::parse("RECORDING_LENGTH=30\nSEGMENT_DURATION=20\n").unwrap();
        assert_eq!(both.get("SEGMENT_DURATION"), Some("20"));
        let blank = Config::parse("RECORDING_LENGTH=30\nSEGMENT_DURATION=\n").unwrap();
        assert_eq!(blank.get("SEGMENT_DURATION"), Some("30"), "blank is unset");
        let neither = Config::parse("OVERLAP=0.5\n").unwrap();
        assert_eq!(neither.get("SEGMENT_DURATION"), None);
        let empty_rl = Config::parse("RECORDING_LENGTH=\n").unwrap();
        assert_eq!(empty_rl.get("SEGMENT_DURATION"), None);
    }

    #[test]
    fn non_avian_config_parses_policy_and_taxa_allowlist() {
        let (default_cfg, warns) = NonAvianConfig::from_raw(None, None);
        assert!(warns.is_empty());
        assert_eq!(default_cfg.policy, NonAvianPolicy::Separate);
        assert!(default_cfg.should_store("Mammalia"));
        assert!(default_cfg.should_store("Amphibia"));

        let (drop_cfg, warns) = NonAvianConfig::from_raw(Some("drop"), None);
        assert!(warns.is_empty());
        assert_eq!(drop_cfg.policy, NonAvianPolicy::Drop);
        assert!(!drop_cfg.should_store("Mammalia"));

        let (subset, warns) = NonAvianConfig::from_raw(Some("separate"), Some("Amphibia, Insecta"));
        assert!(warns.is_empty());
        assert!(subset.should_store("amphibia"));
        assert!(subset.should_store("Insecta"));
        assert!(!subset.should_store("Mammalia"));

        let (bad, warns) = NonAvianConfig::from_raw(Some("bogus"), Some("none"));
        assert_eq!(warns.len(), 1);
        assert_eq!(bad.policy, NonAvianPolicy::Separate);
        assert!(!bad.should_store("Mammalia"));
    }

    #[test]
    fn v301_privacy_threshold_is_empirically_calibrated() {
        assert!((DEFAULT_V3_PRIVACY_THRESHOLD - 0.04).abs() < f32::EPSILON);
        assert_eq!(DEFAULT_V3_PRIVACY_RANK, 0);
    }
}
