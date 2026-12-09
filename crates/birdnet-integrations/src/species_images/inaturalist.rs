//! iNaturalist taxon image and summary provider.
//!
//! # Why iNaturalist behind Wikipedia
//!
//! BirdNET+ V3.0.1 classifies 11,725 taxa — not only birds (*Aves*), but also
//! ~1,921 amphibians, insects, mammals, and reptiles. Wikipedia has reliable
//! photo coverage for common birds, yet a long tail of frogs, treefrogs,
//! cicadas, crickets, katydids, bats, and regional birds have either no
//! Wikipedia article or no free `pageimages` thumbnail.
//!
//! [iNaturalist](https://www.inaturalist.org)'s public v1 taxa API requires no
//! API key, covers every biological class on Earth, and carries per-photo
//! Creative Commons licence codes, photographer attribution, and Wikipedia
//! summaries.
//!
//! # Licensing
//!
//! Matching [`super::AviCommonsClient`] and [`super::FlickrClient`], only
//! photographs under licences that permit both commercial use and adaptation
//! (`CC0`, `CC BY`, `CC BY-SA`) are accepted ([`licence_of`]). Non-commercial
//! (`cc-by-nc*`), no-derivatives (`cc-by-nd*`), all-rights-reserved, and
//! unknown licences are refused as [`ImageError::NotFound`] so a station
//! published by a reserve, visitor centre, or school never shows an unlicensed
//! or unadaptable image.

use std::time::Duration;

use super::provider::ImageProvider;
use super::types::{ImageCredit, ImageError, SpeciesImage, strip_html};
use super::wikipedia::{DEFAULT_THUMB_WIDTH, url_encode};

/// iNaturalist v1 taxa API endpoint (public, no key required).
const INAT_TAXA_API: &str = "https://api.inaturalist.org/v1/taxa";

/// Default request timeout, matching the Wikipedia and Flickr providers.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);

/// Total request attempts (initial + one retry) before giving up.
const MAX_ATTEMPTS: u32 = 2;

/// Map an iNaturalist `license_code` to `(short_name, canonical_url)` when it
/// permits both commercial use and adaptation; `None` otherwise.
///
/// iNaturalist uses lowercase hyphenated slugs (`cc0`, `cc-by`, `cc-by-sa`,
/// `cc-by-nc`, `cc-by-nd`, `cc-by-nc-sa`, `cc-by-nc-nd`) or `null` for all
/// rights reserved. Anything containing `nc` or `nd`, or not explicitly in the
/// permissive set below, is refused.
#[must_use]
pub fn licence_of(code: &str) -> Option<(&'static str, &'static str)> {
    match code.trim().to_ascii_lowercase().as_str() {
        "cc0" => Some((
            "CC0 1.0",
            "https://creativecommons.org/publicdomain/zero/1.0/",
        )),
        "cc-by" => Some(("CC BY 4.0", "https://creativecommons.org/licenses/by/4.0/")),
        "cc-by-sa" => Some((
            "CC BY-SA 4.0",
            "https://creativecommons.org/licenses/by-sa/4.0/",
        )),
        _ => None,
    }
}

/// Non-animal iconic taxon names on iNaturalist, excluded so cross-kingdom
/// homonyms (e.g. *Oenanthe* plants vs wheatears, *Prunella* plants vs
/// accentors) never attach a botanical or fungal photo to an acoustic taxon.
fn is_non_animal_iconic_taxon(taxon: &serde_json::Value) -> bool {
    taxon
        .get("iconic_taxon_name")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .is_some_and(|name| {
            name.eq_ignore_ascii_case("Plantae")
                || name.eq_ignore_ascii_case("Fungi")
                || name.eq_ignore_ascii_case("Protozoa")
                || name.eq_ignore_ascii_case("Chromista")
        })
}

/// Extract a clean photographer credit from iNaturalist's `attribution` string
/// (typically `"(c) Jane Doe, some rights reserved (CC BY)"`,
/// `"no rights reserved"`, or `"no rights reserved (CC0)"`).
fn clean_attribution(raw: &str) -> String {
    let plain = strip_html(raw);
    let trimmed = plain
        .strip_prefix("(c)")
        .or_else(|| plain.strip_prefix("(C)"))
        .or_else(|| plain.strip_prefix('©'))
        .unwrap_or(&plain)
        .trim();
    // Strip trailing ", some rights reserved (...)" / ", no rights reserved (...)"
    // / ", all rights reserved (...)" case-insensitively.
    let lower = trimmed.to_ascii_lowercase();
    let cutoff = [
        ", some rights reserved",
        ", no rights reserved",
        ", all rights reserved",
    ]
    .into_iter()
    .filter_map(|needle| lower.find(needle))
    .min();
    let before_rights = cutoff.map_or(trimmed, |idx| &trimmed[..idx]).trim();
    let before_lower = before_rights.to_ascii_lowercase();
    if before_lower.starts_with("no rights reserved")
        || before_lower.starts_with("some rights reserved")
        || before_lower.starts_with("all rights reserved")
    {
        String::new()
    } else {
        before_rights.trim_end_matches(',').trim().to_owned()
    }
}

/// iNaturalist species image provider.
///
/// Queries the public iNaturalist v1 taxa API by exact scientific name, accepts
/// only CC0 / CC BY / CC BY-SA default taxon photos, and attaches structured
/// [`ImageCredit`] metadata alongside any Wikipedia summary.
#[derive(Debug)]
pub struct INaturalistClient {
    http: reqwest::Client,
    thumb_width: u32,
}

impl INaturalistClient {
    /// Create a new client with the default thumbnail width.
    ///
    /// # Errors
    ///
    /// Returns [`ImageError::Http`] if the HTTP client cannot be built.
    pub fn new() -> Result<Self, ImageError> {
        Self::with_thumb_width(DEFAULT_THUMB_WIDTH)
    }

    /// Create a new client recording `thumb_width` on returned [`SpeciesImage`]s.
    ///
    /// # Errors
    ///
    /// Returns [`ImageError::Http`] if the HTTP client cannot be built.
    pub fn with_thumb_width(thumb_width: u32) -> Result<Self, ImageError> {
        let http = reqwest::Client::builder()
            .timeout(DEFAULT_TIMEOUT)
            .user_agent("BirdNet-Behavior/0.2 (+https://github.com/tomtom215/BirdNet-Behavior)")
            .build()
            .map_err(|e| ImageError::Http(e.to_string()))?;
        Ok(Self { http, thumb_width })
    }

    /// GET `url` and parse the JSON body, retrying once on transient failure.
    async fn get_json(&self, url: &str) -> Result<serde_json::Value, ImageError> {
        let mut last_error = ImageError::Http("no attempts made".into());
        for attempt in 0..MAX_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_secs(2_u64.pow(attempt))).await;
            }
            match self.http.get(url).send().await {
                Ok(resp) if resp.status().is_success() => {
                    let body = resp
                        .text()
                        .await
                        .map_err(|e| ImageError::Http(e.to_string()))?;
                    return serde_json::from_str(&body).map_err(|e| ImageError::Api(e.to_string()));
                }
                Ok(resp) => {
                    let status = resp.status();
                    last_error = ImageError::Api(format!("HTTP {status}"));
                    // Only retry transient server errors or 429 rate-limit responses;
                    // permanent 4xx client errors fail fast without sleeping.
                    if status.is_client_error() && status != reqwest::StatusCode::TOO_MANY_REQUESTS
                    {
                        return Err(last_error);
                    }
                }
                Err(e) => {
                    last_error = ImageError::Http(e.to_string());
                }
            }
        }
        Err(last_error)
    }

    /// Parse the iNaturalist `/v1/taxa` JSON response for `scientific_name`.
    ///
    /// Matches strictly on the taxon's scientific `name` (case-insensitive) so
    /// partial search hits never attach the wrong animal's photograph to a
    /// species. Refuses any photo whose `license_code` is missing or restricted.
    ///
    /// # Errors
    ///
    /// Returns [`ImageError::Api`] if the response has no `results` array, or
    /// [`ImageError::NotFound`] if no matching taxon carries a commercially
    /// usable, attributable default photograph.
    pub(super) fn parse_response(
        json: &serde_json::Value,
        scientific_name: &str,
        thumb_width: u32,
    ) -> Result<SpeciesImage, ImageError> {
        let results = json
            .get("results")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| ImageError::Api("unexpected iNaturalist taxa response".into()))?;

        let want = scientific_name.trim();
        let mut last_refusal: Option<ImageError> = None;
        for taxon in results.iter().filter(|r| {
            !is_non_animal_iconic_taxon(r)
                && r.get("name")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|n| n.trim().eq_ignore_ascii_case(want))
        }) {
            match Self::extract_taxon_image(taxon, want, scientific_name, thumb_width) {
                Ok(img) => return Ok(img),
                Err(err) => last_refusal = Some(err),
            }
        }
        Err(last_refusal.unwrap_or_else(|| ImageError::NotFound(scientific_name.to_owned())))
    }

    /// Extract a validated, commercially usable [`SpeciesImage`] from one
    /// exact-name iNaturalist taxon object.
    fn extract_taxon_image(
        taxon: &serde_json::Value,
        want: &str,
        scientific_name: &str,
        thumb_width: u32,
    ) -> Result<SpeciesImage, ImageError> {
        let taxon_id = taxon
            .get("id")
            .and_then(serde_json::Value::as_u64)
            .filter(|&id| id > 0)
            .ok_or_else(|| ImageError::NotFound(scientific_name.to_owned()))?;

        let photo = taxon
            .get("default_photo")
            .filter(|p| p.is_object())
            .ok_or_else(|| ImageError::NotFound(scientific_name.to_owned()))?;

        let code = photo
            .get("license_code")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                ImageError::NotFound(format!(
                    "{scientific_name}: iNaturalist photo has no licence"
                ))
            })?;

        let (licence, licence_url) = licence_of(code).ok_or_else(|| {
            ImageError::NotFound(format!(
                "{scientific_name}: iNaturalist photo licence '{code}' forbids adaptation or commercial use"
            ))
        })?;

        let raw_url = photo
            .get("medium_url")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                photo
                    .get("url")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|u| !u.is_empty())
                    .map(|u| match u.rsplit_once("/square.") {
                        Some((prefix, suffix)) => format!("{prefix}/medium.{suffix}"),
                        None => u.to_owned(),
                    })
            })
            .ok_or_else(|| ImageError::NotFound(scientific_name.to_owned()))?;

        if !raw_url.starts_with("https://") {
            return Err(ImageError::NotFound(format!(
                "{scientific_name}: non-HTTPS iNaturalist photo URL"
            )));
        }

        let author = photo
            .get("attribution")
            .and_then(serde_json::Value::as_str)
            .map_or_default(clean_attribution);

        let title = taxon
            .get("preferred_common_name")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(want)
            .to_owned();

        let description = taxon
            .get("wikipedia_summary")
            .and_then(serde_json::Value::as_str)
            .map(strip_html)
            .filter(|s| !s.is_empty());

        let wiki_url = taxon
            .get("wikipedia_url")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
            .map(ToOwned::to_owned);

        let source_url = format!("https://www.inaturalist.org/taxa/{taxon_id}");

        Ok(SpeciesImage {
            url: raw_url,
            cached_path: None,
            width: thumb_width,
            description,
            wiki_url,
            credit: Some(ImageCredit {
                title,
                author,
                source: "iNaturalist".to_owned(),
                source_url,
                licence: licence.to_owned(),
                licence_url: licence_url.to_owned(),
            }),
        })
    }
}

impl ImageProvider for INaturalistClient {
    fn fetch<'life0, 'life1, 'async_trait>(
        &'life0 self,
        scientific_name: &'life1 str,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<SpeciesImage, ImageError>>
                + Send
                + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let trimmed = scientific_name.trim();
            if trimmed.is_empty() {
                return Err(ImageError::NotFound(String::new()));
            }
            let encoded = url_encode(trimmed);
            // Omit an overly narrow `rank=` filter so higher-rank acoustic taxa
            // (e.g. family/complex labels in BirdNET+ V3.0.1) can still match;
            // `parse_response` enforces an exact case-insensitive scientific
            // name match so partial search hits are never accepted.
            let url = format!("{INAT_TAXA_API}?q={encoded}&per_page=10&is_active=true");
            let json = self.get_json(&url).await?;
            Self::parse_response(&json, trimmed, self.thumb_width)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn licence_filter_accepts_only_commercial_and_adaptable_cc() {
        assert_eq!(
            licence_of("cc0").map(|(n, _)| n),
            Some("CC0 1.0"),
            "CC0 is permitted"
        );
        assert_eq!(licence_of("CC-BY").map(|(n, _)| n), Some("CC BY 4.0"));
        assert_eq!(licence_of("cc-by-sa").map(|(n, _)| n), Some("CC BY-SA 4.0"));
        for rejected in [
            "cc-by-nc",
            "cc-by-nd",
            "cc-by-nc-sa",
            "cc-by-nc-nd",
            "all-rights-reserved",
            "",
            "proprietary",
        ] {
            assert!(
                licence_of(rejected).is_none(),
                "{rejected:?} must be refused"
            );
        }
    }

    #[test]
    fn parses_non_bird_amphibian_with_cc_photo_credit_and_summary() {
        let payload = json!({
            "results": [
                {
                    "id": 999_999,
                    "name": "Hyla chrysoscelis",
                    "preferred_common_name": "Cope's Gray Treefrog",
                    "default_photo": {
                        "medium_url": "https://inaturalist-open-data.s3.amazonaws.com/photos/1/medium.jpg",
                        "license_code": "cc-by",
                        "attribution": "(c) Wrong Frog, some rights reserved (CC BY)"
                    }
                },
                {
                    "id": 23861,
                    "name": "Hyla versicolor",
                    "preferred_common_name": "Gray Treefrog",
                    "wikipedia_url": "https://en.wikipedia.org/wiki/Gray_treefrog",
                    "wikipedia_summary": "The <b>gray treefrog</b> is a species of small arboreal hylid frog native to eastern North America.",
                    "default_photo": {
                        "medium_url": "https://inaturalist-open-data.s3.amazonaws.com/photos/42/medium.jpg",
                        "license_code": "cc-by-sa",
                        "attribution": "(c) Jane Naturalist, some rights reserved (CC BY-SA)"
                    }
                }
            ]
        });

        let img = INaturalistClient::parse_response(&payload, "Hyla versicolor", 300)
            .expect("exact match parses");
        assert_eq!(
            img.url,
            "https://inaturalist-open-data.s3.amazonaws.com/photos/42/medium.jpg"
        );
        assert_eq!(
            img.description.as_deref(),
            Some(
                "The gray treefrog is a species of small arboreal hylid frog native to eastern North America."
            )
        );
        assert_eq!(
            img.wiki_url.as_deref(),
            Some("https://en.wikipedia.org/wiki/Gray_treefrog")
        );
        let credit = img.credit.expect("attributable credit");
        assert!(credit.is_attributable());
        assert_eq!(credit.title, "Gray Treefrog");
        assert_eq!(credit.author, "Jane Naturalist");
        assert_eq!(credit.source, "iNaturalist");
        assert_eq!(credit.source_url, "https://www.inaturalist.org/taxa/23861");
        assert_eq!(credit.licence, "CC BY-SA 4.0");
    }

    #[test]
    fn refuses_non_commercial_photo_and_wrong_species_match() {
        let nc = json!({
            "results": [{
                "id": 23861,
                "name": "Hyla versicolor",
                "default_photo": {
                    "medium_url": "https://inaturalist-open-data.s3.amazonaws.com/photos/42/medium.jpg",
                    "license_code": "cc-by-nc",
                    "attribution": "(c) Someone, some rights reserved (CC BY-NC)"
                }
            }]
        });
        assert!(matches!(
            INaturalistClient::parse_response(&nc, "Hyla versicolor", 300),
            Err(ImageError::NotFound(_))
        ));

        let wrong_species = json!({
            "results": [{
                "id": 999_999,
                "name": "Hyla chrysoscelis",
                "default_photo": {
                    "medium_url": "https://inaturalist-open-data.s3.amazonaws.com/photos/1/medium.jpg",
                    "license_code": "cc0",
                    "attribution": "no rights reserved"
                }
            }]
        });
        assert!(matches!(
            INaturalistClient::parse_response(&wrong_species, "Hyla versicolor", 300),
            Err(ImageError::NotFound(_))
        ));
    }

    #[test]
    fn upgrades_square_url_to_medium_when_medium_url_absent() {
        let payload = json!({
            "results": [{
                "id": 54321,
                "name": "Tettigonia viridissima",
                "preferred_common_name": "Great Green Bush-Cricket",
                "default_photo": {
                    "url": "https://static.inaturalist.org/photos/99/square.jpeg",
                    "license_code": "cc0",
                    "attribution": "no rights reserved"
                }
            }]
        });
        let img = INaturalistClient::parse_response(&payload, "Tettigonia viridissima", 300)
            .expect("square url upgraded");
        assert_eq!(
            img.url,
            "https://static.inaturalist.org/photos/99/medium.jpeg"
        );
        let credit = img.credit.expect("credit");
        assert_eq!(credit.author, "");
        assert_eq!(credit.licence, "CC0 1.0");
        assert!(credit.is_attributable());
    }

    #[test]
    fn clean_attribution_strips_mixed_case_rights_suffix() {
        assert_eq!(
            clean_attribution("(C) Jane Naturalist, Some Rights Reserved (CC BY)"),
            "Jane Naturalist"
        );
        assert_eq!(
            clean_attribution("© Dr. Bio, No Rights Reserved (CC0)"),
            "Dr. Bio"
        );
        assert_eq!(clean_attribution("No Rights Reserved"), "");
        assert_eq!(clean_attribution("no rights reserved (CC0)"), "");
        assert_eq!(clean_attribution("(c) some rights reserved (CC BY)"), "");
    }

    #[test]
    fn skips_non_animal_homonyms_and_restricted_duplicates() {
        // Cross-kingdom homonym: Oenanthe (water-dropwort plant) precedes
        // Oenanthe (wheatear birds). Only the animal match may be accepted.
        let homonym = json!({
            "results": [
                {
                    "id": 51465,
                    "name": "Oenanthe",
                    "iconic_taxon_name": "Plantae",
                    "preferred_common_name": "Water-dropworts",
                    "default_photo": {
                        "medium_url": "https://static.inaturalist.org/photos/1/medium.jpg",
                        "license_code": "cc0",
                        "attribution": "no rights reserved (CC0)"
                    }
                },
                {
                    "id": 12807,
                    "name": "Oenanthe",
                    "iconic_taxon_name": "Aves",
                    "preferred_common_name": "Wheatears",
                    "default_photo": {
                        "medium_url": "  https://static.inaturalist.org/photos/2/medium.jpg  ",
                        "license_code": "cc-by",
                        "attribution": "(c) Field Birder, some rights reserved (CC BY)"
                    }
                }
            ]
        });
        let img = INaturalistClient::parse_response(&homonym, "Oenanthe", 300)
            .expect("animal taxon selected over plant homonym");
        assert_eq!(
            img.url,
            "https://static.inaturalist.org/photos/2/medium.jpg"
        );
        let credit = img.credit.expect("credit");
        assert_eq!(credit.title, "Wheatears");
        assert_eq!(credit.source_url, "https://www.inaturalist.org/taxa/12807");

        // Plant-only response must be refused rather than showing a flower.
        let plant_only = json!({
            "results": [{
                "id": 51465,
                "name": "Oenanthe",
                "iconic_taxon_name": "Plantae",
                "default_photo": {
                    "medium_url": "https://static.inaturalist.org/photos/1/medium.jpg",
                    "license_code": "cc0",
                    "attribution": "no rights reserved (CC0)"
                }
            }]
        });
        assert!(matches!(
            INaturalistClient::parse_response(&plant_only, "Oenanthe", 300),
            Err(ImageError::NotFound(_))
        ));

        // Restricted first duplicate skipped in favour of a later permissive match.
        let duplicate = json!({
            "results": [
                {
                    "id": 100,
                    "name": "Hyla versicolor",
                    "iconic_taxon_name": "Amphibia",
                    "default_photo": {
                        "medium_url": "https://static.inaturalist.org/photos/10/medium.jpg",
                        "license_code": "cc-by-nc",
                        "attribution": "(c) Restricted"
                    }
                },
                {
                    "id": 23861,
                    "name": "Hyla versicolor",
                    "iconic_taxon_name": "Amphibia",
                    "default_photo": {
                        "medium_url": "https://static.inaturalist.org/photos/20/medium.jpg",
                        "license_code": "cc-by",
                        "attribution": "(c) Open Naturalist, some rights reserved (CC BY)"
                    }
                }
            ]
        });
        let ok = INaturalistClient::parse_response(&duplicate, "Hyla versicolor", 300)
            .expect("second permissive match accepted");
        assert_eq!(
            ok.url,
            "https://static.inaturalist.org/photos/20/medium.jpg"
        );
    }
}
