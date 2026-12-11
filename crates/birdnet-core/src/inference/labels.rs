//! Species label loading and lookup.
//!
//! `BirdNET` models output logits indexed by species. This module loads
//! label files (one `Scientific_Common` pair per line) and provides
//! bidirectional lookup.

use std::collections::HashMap;
use std::fmt;
use std::path::Path;

/// The BirdNET V2.4 label file with BirdNET-Pi's English names, one
/// `Scientific_Common` line per class in the model's output order.
///
/// Compiled in so that `--install-model birdnet-v24` can write it without a
/// download, and so that a station recording with V2.4 stores the same common
/// name BirdNET-Pi stores for the same class. The birdnet-go label file V2.4 is
/// otherwise paired with names 460 of its 6 522 classes differently, which would
/// split one species into two the moment a BirdNET-Pi history is imported.
/// `scripts/build-v24-labels.py` regenerates it and explains the provenance;
/// `data/labels/README.md` records the inputs.
pub const BIRDNET_V24_ENGLISH_LABELS: &str = include_str!("../../data/labels/birdnet-v24-en.txt");

/// The lowercase hex SHA-256 of [`BIRDNET_V24_ENGLISH_LABELS`], which is what
/// the model catalogue pins and what `analysis_runs.labels_sha256` records for
/// a station that installed it.
pub const BIRDNET_V24_ENGLISH_LABELS_SHA256: &str =
    "3773334c2ad218bde0ac083dd0b6e839a5cf34e84a6017830b9f446fbb57a215";

/// The Perch v2 label file in the form this station's loader reads: a
/// `sci_name,com_name` CSV, one row per class in the model's output order,
/// 14 795 rows.
///
/// Google publishes Perch v2's classes as a bare list led by a line naming the
/// label set, with Windows line ends, and the ONNX conversion this project
/// installs ships no labels at all, so an operator had to find that list and
/// reshape it by hand; labels are positional, so a mistake is not an error but a
/// station reporting species under other species' names. Compiled in so that
/// `--install-model perch-v2` writes it without a download.
/// `scripts/build-perch-labels.py` regenerates it and states what it refuses;
/// `data/labels/README.md` records the provenance.
pub const PERCH_V2_LABELS: &str = include_str!("../../data/labels/perch-v2.csv");

/// The lowercase hex SHA-256 of [`PERCH_V2_LABELS`], which is what the model
/// catalogue pins and what `analysis_runs.labels_sha256` records for a station
/// that installed it.
pub const PERCH_V2_LABELS_SHA256: &str =
    "1ddc4a95831dd09f4b407d173f5a0a8bbb5a9425ba74e8a71d3959a9794216b0";

/// A species label entry.
#[derive(Debug, Clone)]
pub struct SpeciesLabel {
    /// Zero-based index in the model output.
    pub index: usize,
    /// Scientific name (e.g., "Turdus merula").
    pub scientific_name: String,
    /// Common name (e.g., "Eurasian Blackbird").
    pub common_name: String,
    /// Stable BirdNET taxonomy identifier (e.g. `"BN00001"` for *Abeillia
    /// abeillei*, `"BN22686"` for *Homo sapiens*), carried by BirdNET+ V3.0.1
    /// (`birdnet_id` CSV column) and Geomodel V4.0 (column 0 of its TSV).
    ///
    /// Joining classifier and geomodel vocabularies on this identifier avoids
    /// taxonomic name drift completely.
    pub birdnet_id: Option<String>,
    /// The eBird species code (e.g. `"zothaw"` for *Buteo albonotatus*), when
    /// the label file carries one: column 1 of the legacy geomodel TSV, or a
    /// `species_code` / `ebird_code` column in a V3.0 CSV. `None` for the V2.4
    /// text format and for rows without one.
    ///
    /// eBird's species pages are keyed on this code, not on the scientific
    /// name, so the "View on eBird" link needs it (NP-1). Non-bird taxa in
    /// the geomodel file carry a numeric identifier here instead; it is kept
    /// verbatim, and whether eBird has a page for it is eBird's to answer.
    pub species_code: Option<String>,
    /// Taxonomic order from the V3 CSV's `order` column (e.g.
    /// `"Piciformes"`), or `None` for a format or a row without one.
    ///
    /// It is the only rank above genus the shipped label file carries — the
    /// header is `idx;id;sci_name;com_name;class;order`, with **no family
    /// column** — so it is what browsing by higher rank can honestly offer.
    /// 11 555 of the pinned file's 11 560 rows have one, across 75 distinct
    /// values.
    pub order: Option<String>,
    /// Taxonomic class from the V3 CSV's `class` / `taxon_group` column (e.g.
    /// `"Aves"`, `"Amphibia"`, `"Insecta"`, `"Mammalia"`), or `None` for the
    /// V2.4 text format, which has no such column.
    ///
    /// The Global 11K/12K model is not a bird-only classifier — it carries
    /// insects, amphibians, and mammals too, and for some of them the `com_name`
    /// column simply repeats the scientific name. An operator seeing *Tettigonia
    /// viridissima* in a feed of blue tits and great tits has no way to tell
    /// whether that is a bird they have never heard of, or a bush-cricket. The
    /// CSV answers that in a column the parser used to drop on the floor;
    /// keeping it lets a caller label or filter non-birds rather than guess.
    pub class: Option<String>,
    /// Canonical numeric iNaturalist taxon ID (e.g. `"6028"` for *Abeillia
    /// abeillei*, `"43584"` for *Homo sapiens*), carried by BirdNET+ V3.0.1's
    /// `inat_id` CSV column. `None` for formats or rows without a positive
    /// integer ID.
    pub inat_id: Option<String>,
}

impl SpeciesLabel {
    /// The genus: the first word of a binomial scientific name.
    ///
    /// `None` for a single-word label, which names a rank above species and
    /// whose rank the name alone does not settle — the pinned classifier file
    /// has 55 of them, 14 family names ending `-idae` (*Acrididae*) beside 41
    /// bare genera (*Alouatta*) and a handful of higher ranks (*Cetacea*).
    /// Guessing which is which from a suffix would put families in a genus
    /// list, so a one-word label simply has no genus here.
    ///
    /// A name with *more* than two words still has one: the file carries
    /// trinomials (*Arctocephalus pusillus pusillus*), hybrids
    /// (*Dryophytes chrysoscelis x femoralis*) and domestic-type annotations
    /// (*Bos taurus (Domestic type)*), and the first word is the genus in
    /// every case.
    #[must_use]
    pub fn genus(&self) -> Option<&str> {
        let mut words = self.scientific_name.split_whitespace();
        let first = words.next()?;
        words.next().map(|_| first)
    }
}

/// A collection of species labels.
#[derive(Debug, Clone)]
pub struct LabelSet {
    labels: Vec<SpeciesLabel>,
}

/// Errors during label loading.
#[derive(Debug)]
pub enum LabelError {
    /// File I/O error.
    Io(std::io::Error),
    /// Invalid label file format.
    Format(String),
}

impl fmt::Display for LabelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "label I/O error: {e}"),
            Self::Format(msg) => write!(f, "label format error: {msg}"),
        }
    }
}

impl std::error::Error for LabelError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Format(_) => None,
        }
    }
}

impl From<std::io::Error> for LabelError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl LabelSet {
    /// Load labels from a file, auto-detecting the format.
    ///
    /// Two formats are supported:
    ///
    /// - **V2.4 txt**: one `Scientific name_Common name` entry per line.
    /// - **V3.0 CSV**: comma-separated with a header row containing at least
    ///   `sci_name` and `com_name` columns (`BirdNET+` V3.0 / Zenodo format).
    ///
    /// The format is detected from the first non-blank line:
    ///
    /// | First line contains | Format | Parser |
    /// |---------------------|--------|--------|
    /// | `,`/`;` **and** `sci_name` | V3.0 classifier CSV | [`Self::parse_csv`] |
    /// | a tab | geomodel TSV | [`Self::parse_tsv`] |
    /// | neither | V2.4 `Scientific_Common` text | [`Self::parse`] |
    ///
    /// The tab is what separates the three: the CSV header is comma- or
    /// semicolon-delimited and the underscore format is a single field, so
    /// neither contains one.
    ///
    /// # Errors
    ///
    /// Returns `LabelError` if the file cannot be read or has invalid format.
    pub fn load(path: &Path) -> Result<Self, LabelError> {
        let content = std::fs::read_to_string(path)?;
        Self::load_from_str(&content)
    }

    /// Load labels from a file, selecting localized common names when the file
    /// is a multilingual V3.0.1 CSV carrying `common_name_<lang>` columns.
    ///
    /// Falls back to the row's English `common_name` whenever the localized
    /// cell is blank or the file format carries no localized columns. The
    /// canonical `scientific_name` and `birdnet_id` fields are never altered.
    ///
    /// # Errors
    ///
    /// Returns `LabelError` if the file cannot be read or has invalid format.
    pub fn load_with_language(path: &Path, lang: &str) -> Result<Self, LabelError> {
        let content = std::fs::read_to_string(path)?;
        Self::load_from_str_with_language(&content, lang)
    }

    /// Parse labels from a string, auto-detecting the format.
    ///
    /// Same format detection as [`Self::load`] but accepts an in-memory string.
    /// Useful for testing and embedded label data.
    ///
    /// # Errors
    ///
    /// Returns `LabelError::Format` if no labels can be parsed.
    pub fn load_from_str(content: &str) -> Result<Self, LabelError> {
        Self::load_from_str_with_language(content, "en")
    }

    /// Parse labels from a string with localized common names for `lang` when
    /// the input is a multilingual CSV carrying `common_name_<lang>` columns.
    ///
    /// Non-CSV formats and CSVs without a matching `common_name_<lang>` column
    /// keep their canonical English common names.
    ///
    /// # Errors
    ///
    /// Returns `LabelError::Format` if no labels can be parsed.
    pub fn load_from_str_with_language(content: &str, lang: &str) -> Result<Self, LabelError> {
        // Strip BOM for detection.
        let check = content.trim_start_matches('\u{feff}');
        let first = check.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
        // CSV if the header contains sci_name or scientific_name with ',' or ';'.
        if is_csv_label_header(first) {
            Self::parse_csv_with_language(content, lang)
        } else if first.contains('\t') {
            Self::parse_tsv(content)
        } else {
            Self::parse(content)
        }
    }

    /// Parse labels from a V2.4-style text file.
    ///
    /// Each line should contain `Scientific_Common` (underscore-separated).
    /// Empty lines and lines starting with `#` are skipped.
    ///
    /// # Errors
    ///
    /// Returns `LabelError::Format` if any line cannot be parsed.
    pub fn parse(content: &str) -> Result<Self, LabelError> {
        // A byte-order mark is not whitespace to `trim`; left in, it becomes
        // part of the first species' scientific name.
        let content = content.strip_prefix('\u{feff}').unwrap_or(content);
        let mut labels = Vec::new();
        let mut blank_since_label = false;

        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() {
                blank_since_label |= !labels.is_empty();
                continue;
            }
            if line.starts_with('#') {
                continue;
            }
            if blank_since_label {
                return Err(interior_blank(line));
            }

            // BirdNET label format: "Scientific name_Common name"
            let Some((sci, com)) = line.split_once('_') else {
                return Err(LabelError::Format(format!(
                    "expected 'Scientific_Common', got: {line}"
                )));
            };

            labels.push(SpeciesLabel {
                index: labels.len(),
                scientific_name: sci.to_string(),
                common_name: com.to_string(),
                // The V2.4 text format carries no taxonomy and no code.
                birdnet_id: None,
                class: None,
                order: None,
                species_code: None,
                inat_id: None,
            });
        }

        if labels.is_empty() {
            return Err(LabelError::Format("no labels found".into()));
        }

        Ok(Self { labels })
    }

    /// Parse the geomodel's tab-separated label file.
    ///
    /// The BirdNET geomodel ships its labels as
    /// `species_code<TAB>scientific_name<TAB>common_name`, one line per model
    /// output, line 1 being output index 0. The leading eBird species code is
    /// kept as [`SpeciesLabel::species_code`]: the pipeline compares scientific
    /// names, but eBird's species pages are keyed on the code, so the species
    /// page's "View on eBird" link needs it (NP-1).
    ///
    /// A two-column row is read as `scientific<TAB>common` — there is no code
    /// to drop. Anything narrower names no species and is rejected rather than
    /// admitted with an empty name, which would match every blank lookup.
    ///
    /// Empty lines and `#` comments are skipped, as in [`Self::parse`].
    ///
    /// # Errors
    ///
    /// Returns [`LabelError::Format`] if a row has fewer than two non-empty
    /// columns, or if the file contains no labels at all.
    pub fn parse_tsv(content: &str) -> Result<Self, LabelError> {
        // As in `parse`: strip a byte-order mark before it joins the first
        // column of the first row.
        let content = content.strip_prefix('\u{feff}').unwrap_or(content);
        let mut labels = Vec::new();
        let mut blank_since_label = false;

        for line in content.lines() {
            let line = line.trim_end_matches(['\r', '\n']);
            if line.trim().is_empty() {
                blank_since_label |= !labels.is_empty();
                continue;
            }
            if line.trim_start().starts_with('#') {
                continue;
            }
            if blank_since_label {
                return Err(interior_blank(line));
            }

            let cols: Vec<&str> = line.split('\t').map(str::trim).collect();
            // 3+ columns: code, scientific, common. Exactly 2: scientific,
            // common. Extra trailing columns are ignored rather than refused,
            // so a future column cannot break every station on upgrade.
            let (code, sci, com) = match cols.as_slice() {
                [code, sci, com, ..] => (Some(*code).filter(|c| !c.is_empty()), *sci, *com),
                [sci, com] => (None, *sci, *com),
                _ => {
                    return Err(LabelError::Format(format!(
                        "expected tab-separated 'code<TAB>scientific<TAB>common' \
                         (or 'scientific<TAB>common'), got: {line}"
                    )));
                }
            };

            if sci.is_empty() || com.is_empty() {
                return Err(LabelError::Format(format!(
                    "tab-separated label row has an empty name column: {line}"
                )));
            }

            // Geomodel V4.0 uses `BN00001` taxonomy IDs in column 0 rather than
            // eBird species codes; keep `BN<digits>` in `birdnet_id` so exact
            // vocabulary joins work without generating broken eBird URLs.
            let (birdnet_id, species_code) = match code {
                Some(c) if is_birdnet_id(c) => (Some(c.to_string()), None),
                Some(c) => (None, Some(c.to_string())),
                None => (None, None),
            };

            labels.push(SpeciesLabel {
                index: labels.len(),
                scientific_name: sci.to_string(),
                common_name: com.to_string(),
                // The geomodel's label file carries no taxonomic columns; the
                // classifier's CSV is where those come from.
                birdnet_id,
                class: None,
                order: None,
                species_code,
                inat_id: None,
            });
        }

        if labels.is_empty() {
            return Err(LabelError::Format("no labels found".into()));
        }

        Ok(Self { labels })
    }

    /// Parse labels from a V3.0 CSV file using its canonical English names.
    ///
    /// Expects a header row with at least `sci_name` and `com_name` columns.
    /// Column order is detected from the header, so extra columns are ignored.
    ///
    /// # Errors
    ///
    /// Returns `LabelError::Format` if the header is missing required columns
    /// or any data row cannot be parsed.
    pub fn parse_csv(content: &str) -> Result<Self, LabelError> {
        Self::parse_csv_with_language(content, "en")
    }

    /// Parse labels from a V3.0 CSV file, picking localized common names from
    /// `common_name_<lang>` columns when present and falling back to the
    /// English `common_name` column whenever a cell is blank.
    ///
    /// Regional tags (such as `es_MX`, `pt_PT`, `zh_CN`) try the exact
    /// regional column first and then its base language column (`es`, `pt`,
    /// `zh`). Traditional Chinese (`zh_TW`) never falls back to `common_name_zh`
    /// because upstream V3.0.1 populates `common_name_zh` with Simplified
    /// Chinese names.
    ///
    /// # Errors
    ///
    /// Returns `LabelError::Format` if the header is missing required columns
    /// or any data row cannot be parsed.
    pub fn parse_csv_with_language(content: &str, lang: &str) -> Result<Self, LabelError> {
        // Strip UTF-8 BOM if present.
        let content = content.strip_prefix('\u{feff}').unwrap_or(content);

        let mut lines = content.lines();

        // Find and parse the header row.
        let header_line = lines
            .find(|l| !l.trim().is_empty())
            .ok_or_else(|| LabelError::Format("CSV file is empty".into()))?;

        // Auto-detect delimiter: prefer ';' (used by V3.0-preview3 Zenodo export),
        // fall back to ',' for standard CSV (including BirdNET+ V3.0.1 Global 12K).
        let delim = if header_line.contains(';') { ';' } else { ',' };

        let headers: Vec<String> = parse_csv_fields(header_line, delim)
            .into_iter()
            .map(|h| h.trim().to_ascii_lowercase())
            .collect();

        let sci_col = headers
            .iter()
            .position(|h| h == "sci_name" || h == "scientific_name")
            .ok_or_else(|| {
                LabelError::Format("CSV missing 'sci_name' / 'scientific_name' column".into())
            })?;

        let com_col = headers
            .iter()
            .position(|h| h == "com_name" || h == "common_name")
            .ok_or_else(|| {
                LabelError::Format("CSV missing 'com_name' / 'common_name' column".into())
            })?;

        let lang_cols = resolve_csv_language_columns(&headers, lang);

        // Optional — V3.0 preview3 uses `class`, V3.0.1 uses `taxon_group`.
        let class_col = headers
            .iter()
            .position(|h| h == "class" || h == "taxon_group");
        // Optional too, and the highest rank preview3 offers.
        let order_col = headers.iter().position(|h| h == "order");
        // Optional: eBird species code (`species_code` in legacy CSV, `ebird_code` in V3.0.1).
        let code_col = headers
            .iter()
            .position(|h| h == "species_code" || h == "ebird_code");
        // Optional: stable BirdNET taxonomy identifier (`BN00001`, ... in V3.0.1).
        let birdnet_id_col = headers.iter().position(|h| h == "birdnet_id");
        // Optional: numeric iNaturalist taxon ID (`inat_id` in V3.0.1).
        let inat_id_col = headers.iter().position(|h| h == "inat_id");

        let mut labels = Vec::new();
        let mut blank_since_label = false;

        for line in lines {
            let line = line.trim();
            if line.is_empty() {
                blank_since_label |= !labels.is_empty();
                continue;
            }
            if blank_since_label {
                return Err(interior_blank(line));
            }

            let fields = parse_csv_fields(line, delim);
            let sci = fields
                .get(sci_col)
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| LabelError::Format(format!("missing sci_name in row: {line}")))?;
            let english_com = fields
                .get(com_col)
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| LabelError::Format(format!("missing com_name in row: {line}")))?;
            let com = first_non_empty_field(&fields, &lang_cols).unwrap_or(english_com);

            // Optional: absent from some exports, and never worth failing a
            // whole 12k-row label file over.
            let class = class_col
                .and_then(|c| fields.get(c))
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let species_code = code_col
                .and_then(|c| fields.get(c))
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let order = order_col
                .and_then(|c| fields.get(c))
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let birdnet_id = birdnet_id_col
                .and_then(|c| fields.get(c))
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let inat_id = inat_id_col
                .and_then(|c| fields.get(c))
                .map(|s| s.trim())
                .filter(|s| {
                    s.bytes().all(|b| b.is_ascii_digit()) && s.parse::<u64>().is_ok_and(|id| id > 0)
                })
                .map(ToString::to_string);

            labels.push(SpeciesLabel {
                index: labels.len(),
                scientific_name: sci.to_string(),
                common_name: com.to_string(),
                birdnet_id,
                class,
                order,
                species_code,
                inat_id,
            });
        }

        if labels.is_empty() {
            return Err(LabelError::Format("no labels found in CSV".into()));
        }

        Ok(Self { labels })
    }

    /// Extract `(scientific_name -> localized common_name)` pairs from a
    /// multilingual V3.0.1 CSV for `lang`.
    ///
    /// Returns an empty map when `content` is not a CSV label file (e.g. V2.4
    /// text or geomodel TSV), when `lang` is English, or when the CSV has no
    /// matching `common_name_<lang>` column. Rows whose localized cells are all
    /// blank are omitted so callers fall back cleanly to bundled or English
    /// names.
    #[must_use]
    pub fn extract_csv_translations(content: &str, lang: &str) -> HashMap<String, String> {
        let mut out = HashMap::new();
        let content = content.strip_prefix('\u{feff}').unwrap_or(content);
        let mut lines = content.lines();
        let Some(header_line) = lines.find(|l| !l.trim().is_empty()) else {
            return out;
        };
        if !is_csv_label_header(header_line) {
            return out;
        }
        let delim = if header_line.contains(';') { ';' } else { ',' };
        let headers: Vec<String> = parse_csv_fields(header_line, delim)
            .into_iter()
            .map(|h| h.trim().to_ascii_lowercase())
            .collect();
        let Some(sci_col) = headers
            .iter()
            .position(|h| h == "sci_name" || h == "scientific_name")
        else {
            return out;
        };
        let lang_cols = resolve_csv_language_columns(&headers, lang);
        if lang_cols.is_empty() {
            return out;
        }

        for line in lines {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let fields = parse_csv_fields(line, delim);
            let Some(sci) = fields
                .get(sci_col)
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            if let Some(localized) = first_non_empty_field(&fields, &lang_cols) {
                out.insert(sci.to_owned(), localized.to_owned());
            }
        }
        out
    }

    /// Create a label set from raw entries (for testing or embedded labels).
    pub fn from_entries(entries: Vec<(String, String)>) -> Self {
        let labels = entries
            .into_iter()
            .enumerate()
            .map(|(index, (scientific_name, common_name))| SpeciesLabel {
                index,
                scientific_name,
                common_name,
                birdnet_id: None,
                class: None,
                order: None,
                species_code: None,
                inat_id: None,
            })
            .collect();
        Self { labels }
    }

    /// Get a label by index.
    pub fn get(&self, index: usize) -> Option<&SpeciesLabel> {
        self.labels.get(index)
    }

    /// Number of labels (species count).
    pub const fn len(&self) -> usize {
        self.labels.len()
    }

    /// Whether the label set is empty.
    pub const fn is_empty(&self) -> bool {
        self.labels.is_empty()
    }

    /// Iterate over all labels.
    pub fn iter(&self) -> impl Iterator<Item = &SpeciesLabel> {
        self.labels.iter()
    }

    /// Find a label by common name (case-insensitive).
    pub fn find_by_common_name(&self, name: &str) -> Option<&SpeciesLabel> {
        let lower = name.to_lowercase();
        self.labels
            .iter()
            .find(|l| l.common_name.to_lowercase() == lower)
    }

    /// Find a label by scientific name (case-insensitive).
    pub fn find_by_scientific_name(&self, name: &str) -> Option<&SpeciesLabel> {
        let lower = name.to_lowercase();
        self.labels
            .iter()
            .find(|l| l.scientific_name.to_lowercase() == lower)
    }

    /// Every (scientific name, eBird species code) pair this set carries, for
    /// the web layer's "View on eBird" link (NP-1). Empty for a label file
    /// without codes.
    pub fn species_codes(&self) -> impl Iterator<Item = (&str, &str)> {
        self.labels
            .iter()
            .filter_map(|l| Some((l.scientific_name.as_str(), l.species_code.as_deref()?)))
    }

    /// Whether any entry in this label set carries a `birdnet_id` (e.g.
    /// `"BN00001"`).
    ///
    /// True for BirdNET+ V3.0.1 Global 12K CSV and BirdNET+ Geomodel V4.0
    /// Global 17K TSV; false for BirdNET V2.4, V3.0-preview3, Perch v2, and
    /// legacy Geomodel V3.0.
    #[must_use]
    pub fn has_birdnet_ids(&self) -> bool {
        self.labels.iter().any(|l| l.birdnet_id.is_some())
    }
}

/// Fast peek at a label file on disk to determine whether it carries
/// `birdnet_id` entries (BirdNET+ V3.0.1 CSV or Geomodel V4.0 TSV) without
/// loading the entire file into memory.
///
/// Returns `false` if the file cannot be opened or read.
#[must_use]
pub fn file_has_birdnet_ids(path: &Path) -> bool {
    use std::io::BufRead as _;

    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let reader = std::io::BufReader::new(file);
    for line in reader.lines().map_while(Result::ok) {
        let trimmed = line.trim_start_matches('\u{feff}').trim();
        if trimmed.is_empty() {
            continue;
        }
        // V3.0.1 CSV header carries a `birdnet_id` column.
        if trimmed.split([',', ';', '\t']).any(|col| {
            col.trim()
                .trim_matches('"')
                .eq_ignore_ascii_case("birdnet_id")
        }) {
            return true;
        }
        // Geomodel V4.0 TSV has no header; column 0 is `BN<digits>` followed by
        // a tab (e.g. `BN00001\tAbeillia abeillei\t...`).
        if let Some((first, _)) = trimmed.split_once('\t')
            && first.starts_with("BN")
            && first.len() > 2
            && first[2..].bytes().all(|b| b.is_ascii_digit())
        {
            return true;
        }
        // First non-empty line was neither a V3.0.1 header nor a Geomodel V4.0
        // row (e.g. V2.4 `Sci_Com`, preview3 `idx;id;sci_name;...`, Perch CSV).
        return false;
    }
    false
}

/// Whether the first non-blank line looks like a V3.0 / Perch CSV label header.
fn is_csv_label_header(first: &str) -> bool {
    let lower_first = first.to_ascii_lowercase();
    (first.contains(',') || first.contains(';'))
        && (lower_first.contains("sci_name") || lower_first.contains("scientific_name"))
}

/// Normalize a language tag (`zh-CN`, `es_MX`, ` DE `) to lowercase
/// underscore-separated form (`zh_cn`, `es_mx`, `de`).
fn normalize_lang_tag(raw: &str) -> String {
    raw.trim().to_ascii_lowercase().replace('-', "_")
}

/// Resolve priority-ordered `common_name_<lang>` column indices in a CSV
/// header for `lang`.
///
/// Matches exact normalized tags first (e.g. `zh_CN` -> `common_name_zh-cn`,
/// `es_MX` -> `common_name_es_mx`), then the base language column (`zh`, `es`,
/// `pt`) when a regional tag was given — except Traditional Chinese (`zh_tw`,
/// `zh_hk`, `zh_hant`), which never falls back to Simplified `common_name_zh`.
pub(crate) fn resolve_csv_language_columns(headers: &[String], lang: &str) -> Vec<usize> {
    let norm = normalize_lang_tag(lang);
    if norm.is_empty() || norm == "en" || norm.starts_with("en_") {
        return Vec::new();
    }

    let find_col = |target: &str| {
        headers.iter().position(|h| {
            h.strip_prefix("common_name_")
                .is_some_and(|suffix| normalize_lang_tag(suffix) == target)
        })
    };

    let mut cols = Vec::with_capacity(2);
    if let Some(exact) = find_col(&norm) {
        cols.push(exact);
    }

    if let Some((base, _region)) = norm.split_once('_') {
        let traditional_chinese = matches!(norm.as_str(), "zh_tw" | "zh_hk" | "zh_hant");
        if !traditional_chinese
            && let Some(fallback) = find_col(base)
            && !cols.contains(&fallback)
        {
            cols.push(fallback);
        }
    }

    cols
}

/// First non-empty trimmed field across priority-ordered CSV column indices.
fn first_non_empty_field<'a>(fields: &'a [String], cols: &[usize]) -> Option<&'a str> {
    cols.iter()
        .filter_map(|&idx| fields.get(idx))
        .map(|s| s.trim())
        .find(|s| !s.is_empty())
}

/// Scan a multilingual CSV once and invoke `on_hit(code, sci_name)` for every
/// row that carries a non-empty localized common name for any code in `codes`.
///
/// No-op for non-CSV label files or CSVs without `common_name_*` columns.
pub(crate) fn visit_csv_language_hits(
    content: &str,
    codes: &[&'static str],
    mut on_hit: impl FnMut(&'static str, &str),
) {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut lines = content.lines();
    let Some(header_line) = lines.find(|l| !l.trim().is_empty()) else {
        return;
    };
    if !is_csv_label_header(header_line) {
        return;
    }
    let delim = if header_line.contains(';') { ';' } else { ',' };
    let headers: Vec<String> = parse_csv_fields(header_line, delim)
        .into_iter()
        .map(|h| h.trim().to_ascii_lowercase())
        .collect();
    let Some(sci_col) = headers
        .iter()
        .position(|h| h == "sci_name" || h == "scientific_name")
    else {
        return;
    };

    let code_cols: Vec<(&'static str, Vec<usize>)> = codes
        .iter()
        .filter_map(|&code| {
            let cols = resolve_csv_language_columns(&headers, code);
            (!cols.is_empty()).then_some((code, cols))
        })
        .collect();
    if code_cols.is_empty() {
        return;
    }

    for line in lines {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let fields = parse_csv_fields(line, delim);
        let Some(sci) = fields
            .get(sci_col)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        for (code, cols) in &code_cols {
            if first_non_empty_field(&fields, cols).is_some() {
                on_hit(code, sci);
            }
        }
    }
}

/// Whether a token is a BirdNET taxonomy v0.5 identifier (`BN` followed by one
/// or more ASCII digits, e.g. `BN00001`, `BN22686`, `BN90067`).
fn is_birdnet_id(token: &str) -> bool {
    token
        .strip_prefix("BN")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

/// Split one RFC-4180 CSV line on `delim`, honouring `"..."` quoted fields and
/// `""` escaped quotes so commas inside localised names never shift columns.
fn parse_csv_fields(line: &str, delim: char) -> Vec<String> {
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    let _ = chars.next();
                    current.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                current.push(c);
            }
        } else if c == '"' && current.trim().is_empty() {
            current.clear();
            in_quotes = true;
        } else if c == delim {
            fields.push(std::mem::take(&mut current));
        } else {
            current.push(c);
        }
    }
    fields.push(current);
    fields
}

/// A blank line between two labels.
///
/// Labels map to model outputs by position, so skipping it would move every
/// later label up one output and name the wrong bird for each of them. A blank
/// line before the first label or after the last shifts nothing and is
/// allowed.
fn interior_blank(next: &str) -> LabelError {
    LabelError::Format(format!(
        "a blank line between labels, before '{next}': labels are matched to the model's \
         outputs by position, so every label after it would name the wrong species; delete \
         the line, or restore the label that was on it"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_v301_csv_with_birdnet_id_taxon_group_ebird_code_and_quoted_commas() {
        let csv = "\
ix,birdnet_id,scientific_name,common_name,taxon_group,inat_id,ebird_code,common_name_en,common_name_fr
0,BN00001,Abeillia abeillei,Emerald-chinned Hummingbird,Aves,6028,emchum1,\"Hummingbird, Emerald\",Colibri
1,BN22686,Homo sapiens,Human,Mammalia,43584,,Human,Humain
2,BN90023,Chainsaw,Chainsaw,Anthropogenic,,,\"Saw, chain\",Tronçonneuse
";
        let set = LabelSet::load_from_str(csv).expect("V3.0.1 CSV parses");
        assert_eq!(set.len(), 3);
        let a = set.get(0).unwrap();
        assert_eq!(a.birdnet_id.as_deref(), Some("BN00001"));
        assert_eq!(a.scientific_name, "Abeillia abeillei");
        assert_eq!(a.common_name, "Emerald-chinned Hummingbird");
        assert_eq!(a.class.as_deref(), Some("Aves"));
        assert_eq!(a.species_code.as_deref(), Some("emchum1"));
        assert_eq!(a.inat_id.as_deref(), Some("6028"));

        let h = set.get(1).unwrap();
        assert_eq!(h.birdnet_id.as_deref(), Some("BN22686"));
        assert_eq!(h.species_code, None);
        assert_eq!(h.class.as_deref(), Some("Mammalia"));
        assert_eq!(h.inat_id.as_deref(), Some("43584"));

        let c = set.get(2).unwrap();
        assert_eq!(c.class.as_deref(), Some("Anthropogenic"));
        assert_eq!(c.inat_id, None);
        assert!(crate::detection::sound_class::is_sound_label(c));

        // Zero, signed, and non-numeric `inat_id` values must never become canonical IDs.
        let bad = "\
ix,birdnet_id,scientific_name,common_name,taxon_group,inat_id
0,BN00001,Testus zero,Zero Id,Aves,0
1,BN00002,Testus plus,Plus Id,Aves,+42
2,BN00003,Testus alpha,Alpha Id,Aves,abc
";
        let bad_set = LabelSet::load_from_str(bad).expect("bad inat_id rows parse");
        for i in 0..3 {
            assert_eq!(bad_set.get(i).unwrap().inat_id, None, "row {i}");
        }
    }

    #[test]
    fn parses_geomodel_v4_tsv_birdnet_ids_without_polluting_ebird_codes() {
        let tsv = "\
BN00001\tAbeillia abeillei\tEmerald-chinned Hummingbird
zothaw\tButeo albonotatus\tZone-tailed Hawk
";
        let set = LabelSet::load_from_str(tsv).expect("TSV parses");
        let v4 = set.get(0).unwrap();
        assert_eq!(v4.birdnet_id.as_deref(), Some("BN00001"));
        assert_eq!(v4.species_code, None);

        let legacy = set.get(1).unwrap();
        assert_eq!(legacy.birdnet_id, None);
        assert_eq!(legacy.species_code.as_deref(), Some("zothaw"));
    }

    /// A blank line *between* labels is refused in every format.
    ///
    /// Labels are matched to model outputs by position, and blank lines were
    /// skipped. A label line blanked rather than deleted therefore moved every
    /// later label up one output: every detection past it named the wrong
    /// bird, and nothing on the detection path checks the count.
    #[test]
    fn a_blank_line_between_labels_is_refused() {
        let text = "Turdus merula_Blackbird\n\nErithacus rubecula_Robin\n";
        assert!(LabelSet::parse(text).is_err(), "text");
        let tsv = "tm\tTurdus merula\tBlackbird\n\ner\tErithacus rubecula\tRobin\n";
        assert!(LabelSet::parse_tsv(tsv).is_err(), "tsv");
        let csv = "sci_name;com_name\nTurdus merula;Blackbird\n\nErithacus rubecula;Robin\n";
        assert!(LabelSet::parse_csv(csv).is_err(), "csv");

        // Counterparts: blank lines before the first label and after the last
        // shift nothing, and comments stay allowed.
        let ok = "\nTurdus merula_Blackbird\n# note\nErithacus rubecula_Robin\n\n\n";
        assert_eq!(LabelSet::parse(ok).unwrap().len(), 2);
        let ok_csv = "sci_name;com_name\nTurdus merula;Blackbird\nErithacus rubecula;Robin\n\n";
        assert_eq!(LabelSet::parse_csv(ok_csv).unwrap().len(), 2);
    }

    /// A byte-order mark must not become part of the first species' name —
    /// the first label (index 0) would otherwise never match its own species
    /// by name anywhere: lists, geomodel alignment, the database.
    #[test]
    fn a_byte_order_mark_does_not_corrupt_the_first_label() {
        let txt = LabelSet::load_from_str(
            "\u{feff}Turdus merula_Eurasian Blackbird\nErithacus rubecula_European Robin\n",
        )
        .unwrap();
        assert_eq!(txt.get(0).unwrap().scientific_name, "Turdus merula");
        let direct = LabelSet::parse("\u{feff}Turdus merula_Eurasian Blackbird\n").unwrap();
        assert_eq!(direct.get(0).unwrap().scientific_name, "Turdus merula");

        let tsv = LabelSet::load_from_str(
            "\u{feff}Turdus merula\tEurasian Blackbird\nErithacus rubecula\tEuropean Robin\n",
        )
        .unwrap();
        assert_eq!(tsv.get(0).unwrap().scientific_name, "Turdus merula");
        let tsv3 =
            LabelSet::parse_tsv("\u{feff}tumer\tTurdus merula\tEurasian Blackbird\n").unwrap();
        assert_eq!(tsv3.get(0).unwrap().scientific_name, "Turdus merula");
    }

    #[test]
    fn parse_valid_labels() {
        let content = "Turdus merula_Eurasian Blackbird\nErithacus rubecula_European Robin\n";
        let labels = LabelSet::parse(content).unwrap();
        assert_eq!(labels.len(), 2);
        assert_eq!(labels.get(0).unwrap().scientific_name, "Turdus merula");
        assert_eq!(labels.get(0).unwrap().common_name, "Eurasian Blackbird");
        assert_eq!(labels.get(1).unwrap().scientific_name, "Erithacus rubecula");
    }

    #[test]
    fn parse_skips_comments_and_blanks() {
        let content = "# Header\n\nTurdus merula_Eurasian Blackbird\n# comment\n";
        let labels = LabelSet::parse(content).unwrap();
        assert_eq!(labels.len(), 1);
    }

    #[test]
    fn parse_empty_returns_error() {
        let result = LabelSet::parse("");
        assert!(result.is_err());
    }

    #[test]
    fn parse_bad_format_returns_error() {
        let result = LabelSet::parse("no underscore here");
        assert!(result.is_err());
    }

    #[test]
    fn find_by_name() {
        let labels = LabelSet::from_entries(vec![
            ("Turdus merula".into(), "Eurasian Blackbird".into()),
            ("Erithacus rubecula".into(), "European Robin".into()),
        ]);
        assert!(labels.find_by_common_name("european robin").is_some());
        assert!(labels.find_by_scientific_name("Turdus merula").is_some());
        assert!(labels.find_by_common_name("nonexistent").is_none());
    }

    #[test]
    fn parse_csv_v3_semicolon_format() {
        // Real BirdNET+ V3.0 Zenodo format uses semicolons and has a BOM.
        let csv = "\u{feff}idx;id;sci_name;com_name;class;order\n\
                   0;abc;Turdus merula;Eurasian Blackbird;Aves;Passeriformes\n\
                   1;def;Erithacus rubecula;European Robin;Aves;Passeriformes\n";
        let labels = LabelSet::parse_csv(csv).unwrap();
        assert_eq!(labels.len(), 2);
        assert_eq!(labels.get(0).unwrap().scientific_name, "Turdus merula");
        assert_eq!(labels.get(0).unwrap().common_name, "Eurasian Blackbird");
        assert_eq!(labels.get(1).unwrap().scientific_name, "Erithacus rubecula");
        assert_eq!(labels.get(1).unwrap().common_name, "European Robin");
    }

    #[test]
    fn parse_csv_comma_format_also_works() {
        let csv = "idx,id,sci_name,com_name,class,order\n\
                   0,abc,Turdus merula,Eurasian Blackbird,Aves,Passeriformes\n";
        let labels = LabelSet::parse_csv(csv).unwrap();
        assert_eq!(labels.len(), 1);
        assert_eq!(labels.get(0).unwrap().scientific_name, "Turdus merula");
    }

    #[test]
    fn load_auto_detects_semicolon_csv() {
        let csv = "\u{feff}idx;id;sci_name;com_name;class;order\n\
                   0;abc;Turdus merula;Eurasian Blackbird;Aves;Passeriformes\n";
        let labels = LabelSet::load_from_str(csv).unwrap();
        assert_eq!(labels.len(), 1);
    }

    #[test]
    fn parse_csv_missing_sci_name_column_errors() {
        let csv = "idx;com_name\n0;Eurasian Blackbird\n";
        assert!(LabelSet::parse_csv(csv).is_err());
    }

    #[test]
    fn parse_csv_missing_com_name_column_errors() {
        let csv = "idx;sci_name\n0;Turdus merula\n";
        assert!(LabelSet::parse_csv(csv).is_err());
    }

    #[test]
    fn parse_csv_columns_in_any_order() {
        // com_name before sci_name — column detection must use header positions
        let csv = "com_name;sci_name\nEurasian Blackbird;Turdus merula\n";
        let labels = LabelSet::parse_csv(csv).unwrap();
        assert_eq!(labels.get(0).unwrap().scientific_name, "Turdus merula");
        assert_eq!(labels.get(0).unwrap().common_name, "Eurasian Blackbird");
    }

    #[test]
    fn parse_csv_strips_bom() {
        let csv_with_bom = "\u{feff}sci_name;com_name\nPica pica;Eurasian Magpie\n";
        let labels = LabelSet::parse_csv(csv_with_bom).unwrap();
        assert_eq!(labels.get(0).unwrap().scientific_name, "Pica pica");
    }

    #[test]
    fn csv_retains_the_taxonomic_class() {
        // The exact header shipped in BirdNET+ V3.0-preview3 Global 11K, as
        // read off a running station.
        let csv = "idx;id;sci_name;com_name;class;order\n\
                   0;3;Abeillia abeillei;Emerald-chinned Hummingbird;Aves;Apodiformes\n\
                   1;9;Tettigonia viridissima;Tettigonia viridissima;Insecta;Orthoptera\n";
        let labels = LabelSet::parse_csv(csv).unwrap();

        assert_eq!(labels.get(0).unwrap().class.as_deref(), Some("Aves"));

        // The case that prompted this: an 11K-model detection whose common name
        // is just the scientific name back again. Nothing in the label itself
        // says "not a bird" — only the class does.
        let cricket = labels.get(1).unwrap();
        assert_eq!(cricket.common_name, cricket.scientific_name);
        assert_eq!(cricket.class.as_deref(), Some("Insecta"));
    }

    #[test]
    fn class_is_absent_rather_than_fatal_when_the_column_is_missing() {
        // Older/other exports carry no `class`, and the V2.4 text format has no
        // columns at all. Both must still load.
        let csv = LabelSet::parse_csv("sci_name;com_name\nPica pica;Eurasian Magpie\n").unwrap();
        assert!(csv.get(0).unwrap().class.is_none());

        let txt = LabelSet::parse("Turdus merula_Eurasian Blackbird\n").unwrap();
        assert!(txt.get(0).unwrap().class.is_none());
    }

    #[test]
    fn label_indices_are_sequential() {
        let labels = LabelSet::from_entries(vec![
            ("A_species".into(), "Species A".into()),
            ("B_species".into(), "Species B".into()),
            ("C_species".into(), "Species C".into()),
        ]);
        for (i, label) in labels.iter().enumerate() {
            assert_eq!(label.index, i);
        }
    }
}

// ── the geomodel's tab-separated label file ─────────────────────────────
//
// These gates were written against the pre-fix parser and observed failing:
// `load_from_str` routed a tab-separated line to `parse`, which requires an
// underscore, so every one returned
//
//     Err(Format("expected 'Scientific_Common', got: 1032549\tPetaurista …"))
//
// The BirdNET geomodel's own label file — the one that ships beside the model
// on the upstream release, and the only thing that says which species each of
// its 12 012 outputs belongs to — is that format. Without this the station
// could only read a third-party rewrite of it.
#[cfg(test)]
mod geomodel_label_format_tests {
    use super::*;

    /// Three columns: eBird species code, scientific name, common name.
    /// Verbatim first lines of `BirdNET+_Geomodel_V3.0.2_Global_12K_Labels.txt`.
    const UPSTREAM: &str = "1032549\tPetaurista albiventer\tWhite-bellied Giant Flying Squirrel\n\
                            1044390\tOrientopsaltria phaeophila\tOrientopsaltria phaeophila\n\
                            zothaw\tButeo albonotatus\tZone-tailed Hawk\n";

    /// NP-1. eBird's species pages are keyed on the code in column 1, which
    /// the parser used to drop with "nothing downstream keys on it". Kept
    /// verbatim now: the bird's `zothaw` and the squirrel's numeric id alike,
    /// and absent where the file has no column for it.
    #[test]
    fn the_species_code_is_kept_for_the_ebird_link() {
        let set = LabelSet::load_from_str(UPSTREAM).expect("the geomodel's own label file");
        assert_eq!(set.get(2).unwrap().species_code.as_deref(), Some("zothaw"));
        assert_eq!(set.get(0).unwrap().species_code.as_deref(), Some("1032549"));
        let pairs: Vec<(&str, &str)> = set.species_codes().collect();
        assert_eq!(pairs.len(), 3, "every row carries a code");
        assert!(pairs.contains(&("Buteo albonotatus", "zothaw")));

        let two_col = LabelSet::load_from_str("Buteo albonotatus\tZone-tailed Hawk\n").unwrap();
        assert_eq!(two_col.get(0).unwrap().species_code, None);
        assert_eq!(two_col.species_codes().count(), 0);

        let v24 = LabelSet::load_from_str("Buteo albonotatus_Zone-tailed Hawk\n").unwrap();
        assert_eq!(
            v24.get(0).unwrap().species_code,
            None,
            "the V2.4 format has no code"
        );

        let csv = LabelSet::load_from_str(
            "species_code,sci_name,com_name\nzothaw,Buteo albonotatus,Zone-tailed Hawk\n,Parus major,Great Tit\n",
        )
        .unwrap();
        assert_eq!(csv.get(0).unwrap().species_code.as_deref(), Some("zothaw"));
        assert_eq!(
            csv.get(1).unwrap().species_code,
            None,
            "an empty cell is no code"
        );
    }

    #[test]
    fn upstream_three_column_tsv_parses() {
        let set = LabelSet::load_from_str(UPSTREAM).expect("the geomodel's own label file");
        assert_eq!(set.len(), 3);

        let first = set.get(0).unwrap();
        assert_eq!(first.scientific_name, "Petaurista albiventer");
        assert_eq!(
            first.common_name, "White-bellied Giant Flying Squirrel",
            "the species code column must not leak into either name"
        );
        assert_eq!(
            set.get(2).unwrap().scientific_name,
            "Buteo albonotatus",
            "line order is the model's output order, so index 2 must be line 3"
        );
    }

    /// Two columns are read as `scientific`, `common` — there is no code to
    /// drop. Without this the 3-column rule would silently take the wrong
    /// pair from a 2-column file.
    #[test]
    fn two_column_tsv_reads_both_columns_as_names() {
        let set = LabelSet::load_from_str("Turdus merula\tEurasian Blackbird\n").unwrap();
        assert_eq!(set.get(0).unwrap().scientific_name, "Turdus merula");
        assert_eq!(set.get(0).unwrap().common_name, "Eurasian Blackbird");
    }

    /// The counterpart that keeps the new branch a discriminator: the two
    /// formats that already worked must not start going through it.
    #[test]
    fn the_existing_formats_are_untouched() {
        let txt = LabelSet::load_from_str("Turdus merula_Eurasian Blackbird\n").unwrap();
        assert_eq!(txt.get(0).unwrap().common_name, "Eurasian Blackbird");

        let csv = LabelSet::load_from_str("sci_name;com_name\nTurdus merula;Eurasian Blackbird\n")
            .unwrap();
        assert_eq!(csv.get(0).unwrap().scientific_name, "Turdus merula");
    }

    /// A single-column tab-free line is still the underscore format's problem
    /// to reject; a one-column *tabbed* line names no species and must not be
    /// accepted as one.
    #[test]
    fn a_tsv_row_with_too_few_columns_is_an_error() {
        assert!(LabelSet::load_from_str("Turdus merula\t\n").is_err());
    }

    const V301_MULTILINGUAL_CSV: &str = concat!(
        "birdnet_id,scientific_name,common_name,taxon_group,ebird_code,",
        "common_name_en,common_name_bg,common_name_de,common_name_es,common_name_es_MX,",
        "common_name_fr,common_name_ja,common_name_pt,common_name_pt_PT,common_name_zh,common_name_zh-CN\n",
        "BN00001,Turdus merula,Common Blackbird,Aves,eurbla,",
        "Common Blackbird,Черен кос,Amsel,Mirlo común,Mirlo común,",
        "Merle noir,ニシクロウタドリ,melro,Melro,欧乌鸫,欧乌鸫\n",
        "BN22686,Homo sapiens,Human,Mammalia,,",
        "Human,,Mensch,Humano,,",
        "Humain,ヒト,Ser Humano,,人類,智人\n",
        "BN99999,Rareus blankus,Rare Blankbird,Aves,,",
        "Rare Blankbird,,,,,,,,,,,\n",
    );

    #[test]
    fn parse_csv_with_language_selects_localized_names_and_falls_back_to_english() {
        for (lang, blackbird, human) in [
            ("de", "Amsel", "Mensch"),
            ("fr", "Merle noir", "Humain"),
            ("es", "Mirlo común", "Humano"),
            ("es_MX", "Mirlo común", "Humano"), // regional blank falls back to base `es`
            ("ja", "ニシクロウタドリ", "ヒト"),
            ("pt", "melro", "Ser Humano"),
            ("pt_PT", "Melro", "Ser Humano"), // regional beats base; blank falls back to `pt`
            ("zh_CN", "欧乌鸫", "智人"),      // matches `common_name_zh-CN`
            ("zh-cn", "欧乌鸫", "智人"),      // case & hyphen insensitive
            ("bg", "Черен кос", "Human"),     // V3.0.1-only language, blank falls back to English
            ("en", "Common Blackbird", "Human"),
        ] {
            let set = LabelSet::load_from_str_with_language(V301_MULTILINGUAL_CSV, lang)
                .expect("multilingual CSV parses");
            let turdus = set.get(0).unwrap();
            assert_eq!(turdus.scientific_name, "Turdus merula", "lang={lang}");
            assert_eq!(turdus.birdnet_id.as_deref(), Some("BN00001"), "lang={lang}");
            assert_eq!(turdus.common_name, blackbird, "lang={lang}");

            let homo = set.get(1).unwrap();
            assert_eq!(homo.scientific_name, "Homo sapiens", "lang={lang}");
            assert_eq!(homo.common_name, human, "lang={lang}");

            // Row with all localized columns blank always falls back to English.
            assert_eq!(
                set.get(2).unwrap().common_name,
                "Rare Blankbird",
                "lang={lang}"
            );
        }
    }

    #[test]
    fn traditional_chinese_does_not_fall_back_to_simplified_zh_column() {
        let map = LabelSet::extract_csv_translations(V301_MULTILINGUAL_CSV, "zh_TW");
        assert!(
            map.is_empty(),
            "zh_TW must not absorb Simplified Chinese common_name_zh: {map:?}"
        );
        let set = LabelSet::load_from_str_with_language(V301_MULTILINGUAL_CSV, "zh_TW").unwrap();
        assert_eq!(set.get(0).unwrap().common_name, "Common Blackbird");
    }

    #[test]
    fn extract_csv_translations_is_noop_for_non_csv_and_english() {
        assert!(
            LabelSet::extract_csv_translations("Turdus merula_Eurasian Blackbird\n", "de")
                .is_empty()
        );
        assert!(LabelSet::extract_csv_translations(V301_MULTILINGUAL_CSV, "en").is_empty());
        let de = LabelSet::extract_csv_translations(V301_MULTILINGUAL_CSV, "de");
        assert_eq!(de.get("Turdus merula").map(String::as_str), Some("Amsel"));
        assert_eq!(de.get("Homo sapiens").map(String::as_str), Some("Mensch"));
        assert!(!de.contains_key("Rareus blankus"));
    }
}
