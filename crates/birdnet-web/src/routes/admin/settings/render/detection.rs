//! Detection thresholds settings section.

use std::collections::HashMap;
use std::fmt::Write as _;

use birdnet_core::detection::corroboration::{ConfirmationLevel, REFERENCE_SPAN};

use super::{get_setting, get_setting_with};
use crate::classifier_setup::ModelDefaults;

pub(super) fn render(out: &mut String, s: &HashMap<String, String>, defaults: ModelDefaults) {
    let conf = get_setting_with(s, defaults, "confidence_threshold");
    let conf_default = super::form_default_for(defaults, "confidence_threshold");
    let sens = get_setting_with(s, defaults, "sensitivity");
    let sens_default = super::form_default_for(defaults, "sensitivity");
    let over = get_setting(s, "overlap");
    let sf = get_setting_with(s, defaults, "sf_thresh");
    let sf_default = super::form_default_for(defaults, "sf_thresh");
    let priv_t = get_setting_with(s, defaults, "privacy_threshold");
    let priv_t_default = super::form_default_for(defaults, "privacy_threshold");
    let v3_priv_default = format!("{:.2}", birdnet_core::config::DEFAULT_V3_PRIVACY_THRESHOLD);
    let priv_rank = get_setting_with(s, defaults, "privacy_rank");
    let priv_rank_default = super::form_default_for(defaults, "privacy_rank");
    // Read from the validator's own constants, so the label and the hint state
    // the range the save enforces and cannot drift from it.
    let rank_min = birdnet_core::config::validate::PRIVACY_RANK_MIN;
    let rank_max = birdnet_core::config::validate::PRIVACY_RANK_MAX;
    let confirm = get_setting(s, "confirmation_level");
    // The one setting on this page whose effect depends on another setting on
    // the same page: with no overlap the gentler levels ask for agreement from
    // a neighbourhood of one, which every detection already has. Rather than
    // leave that to the manual, the option text carries the overlap each level
    // needs — computed from the filter, so it cannot drift from the filter.
    let chunk_secs =
        birdnet_core::detection::pipeline::PipelineConfig::default().chunk_duration_secs;
    let mut options = String::new();
    for level in [
        ConfirmationLevel::Off,
        ConfirmationLevel::Lenient,
        ConfirmationLevel::Moderate,
        ConfirmationLevel::Balanced,
        ConfirmationLevel::Strict,
    ] {
        let name = level.as_str();
        let selected = if name == confirm { " selected" } else { "" };
        let note = match level.minimum_overlap(chunk_secs) {
            None => "never rejects anything".to_owned(),
            Some(need) if need > 0.0 => {
                format!(
                    "{:.0}% — needs overlap {need} s or more",
                    level.required_fraction() * 100.0
                )
            }
            Some(_) => format!(
                "{:.0}% — works at any overlap",
                level.required_fraction() * 100.0
            ),
        };
        let _ = write!(
            options,
            r#"<option value="{name}"{selected}>{name} ({note})</option>"#
        );
    }
    // `type="text" inputmode="decimal"` lets the operator type either
    // `0.75` (en) or `0,75` (de/es/fr/…) on any keyboard. A bare
    // `type="number"` accepts comma in EU browser locales but then
    // silently strips it to `075` on submit, corrupting the value 100×.
    // Server-side normalisation in `build_settings_items` converts both
    // shapes to the canonical period form before storage.
    write!(out,
        r#"
  <section class="card" id="set-detection" aria-labelledby="set-detection-h">
    <h2 class="section-title" id="set-detection-h">Detection Settings</h2>
    <div class="grid-2">
      <div>
        <label for="confidence_threshold">Minimum Confidence (0–1)</label>
        <input id="confidence_threshold" name="confidence_threshold" type="text"
               inputmode="decimal" pattern="[0-9]*[.,]?[0-9]*"
               value="{conf}" placeholder="{conf_default}">
        <p class="hint">Detections below this threshold are discarded. Defaults when unset: 0.50 for BirdNET+ V3.0.1 (calibrated probabilities), 0.70 for BirdNET V2.4 (BirdNET-Pi parity). Decimal separator: <code>.</code> or <code>,</code> (BirdNET-Pi: CONFIDENCE)</p>
      </div>
      <div>
        <label for="sensitivity">Sensitivity (0.5–1.5)</label>
        <input id="sensitivity" name="sensitivity" type="text"
               inputmode="decimal" pattern="[0-9]*[.,]?[0-9]*"
               value="{sens}" placeholder="{sens_default}">
        <p class="hint">Sigmoid sensitivity (0.5–1.5). On BirdNET+ V3.0.1, the default is 1.0 (calibrated scores untouched); values above 1.0 shift recovered logits upward (more detections), matching upstream BirdNET. On BirdNET V2.4, the default is 1.25 and follows BirdNET-Pi's inverted slope (higher values flatten the curve for fewer detections above 0.5). Same key as BirdNET-Pi's SENSITIVITY.</p>
      </div>
    </div>
    <div class="grid-2">
      <div>
        <label for="overlap">Analysis Overlap (0–2.9 seconds)</label>
        <input id="overlap" name="overlap" type="text"
               inputmode="decimal" pattern="[0-9]*[.,]?[0-9]*"
               value="{over}" placeholder="0.0" class="bnb-w-num">
        <p class="hint">Overlap between 3-second analysis windows. Higher = more CPU (BirdNET-Pi: OVERLAP)</p>
      </div>
      <div>
        <label for="sf_thresh">Species Frequency Threshold (0–1)</label>
        <input id="sf_thresh" name="sf_thresh" type="text"
               inputmode="decimal" pattern="[0-9]*[.,]?[0-9]*"
               value="{sf}" placeholder="{sf_default}" class="bnb-w-num">
        <p class="hint">Filter unlikely species by occurrence frequency. Lower = more species. Defaults when unset: 0.10 for BirdNET+ Geomodel V4.0 (~0.3% eBird checklist frequency), 0.03 for BirdNET V2.4's range filter. 0 lets through every species the occurrence model scores; one it has no entry for is never let through while the filter is on. With no location or occurrence model the filter is off. (BirdNET-Pi: SF_THRESH)</p>
      </div>
    </div>
    <div class="grid-2">
      <div>
        <label for="privacy_threshold">Privacy Threshold (0 = disabled)</label>
        <input id="privacy_threshold" name="privacy_threshold" type="text"
               inputmode="decimal" pattern="[0-9]*[.,]?[0-9]*"
               value="{priv_t}" placeholder="{priv_t_default}" class="bnb-w-num">
        <p class="hint">Suppress an analysis window, and its neighbours, when the model's confidence for a human class reaches this value. Lower = suppresses more. Independent of the confidence threshold above. Defaults when unset: {v3_priv_default} for BirdNET+ V3.0.1 (empirically calibrated probability), 0.0 (off; uses Privacy Rank) for BirdNET V2.4. 0 = disabled. Same key as BirdNET-Pi's PRIVACY_THRESHOLD but a different scale (there it is a percentage of the species list), so a BirdNET-Pi value does not carry across.</p>
      </div>
      <div>
        <label for="privacy_rank">Privacy Rank ({rank_min} = disabled, up to {rank_max})</label>
        <input id="privacy_rank" name="privacy_rank" type="text"
               inputmode="numeric" pattern="[0-9]*"
               value="{priv_rank}" placeholder="{priv_rank_default}" class="bnb-w-num">
        <p class="hint">Drop an analysis window, and the windows either side of it, when a human-sound class (speech, whistling, other human noises) ranks among the model's top <em>N</em> classes for that window. Whole number: 10 is BirdNET-Pi's default on V2.4, while V3.0.1 defaults to 0 (off) and uses Privacy Threshold instead because V3.0.1's ambient <em>Homo sapiens</em> prior (~1%) frequently ranks in the top 10 on quiet outdoor air. A larger number drops more windows; {rank_min} turns this rule off. Either rule on its own drops a window. (BirdNET-Pi: derived from PRIVACY_THRESHOLD as max(10, 60 × value).)</p>
      </div>
    </div>
    <div>
      <label for="confirmation_level">Repeat Confirmation</label>
      <select id="confirmation_level" name="confirmation_level">{options}</select>
      <p class="hint">Record a species only when enough of the analysis windows within {REFERENCE_SPAN:.0} seconds heard the same thing. A real bird sings across several windows; a classifier artefact usually fires once. <strong>Needs Analysis Overlap above</strong> — with no overlap there is only one other window to agree with. Not a BirdNET-Pi setting.</p>
    </div>
  </section>"#
    ).unwrap_or_default();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_confirmation_select_shows_the_saved_level_and_not_the_default() {
        // A `<select>` renders every option whatever is saved, so the only
        // thing that carries the operator's choice back onto the page is which
        // option is marked `selected`. Getting that wrong is invisible from the
        // markup and silent in every test that only greps for the field name:
        // the page shows "off", the station runs `strict`, and the operator
        // has no way to tell which is true.
        let mut saved = HashMap::new();
        saved.insert("confirmation_level".to_string(), "strict".to_string());
        let mut out = String::new();
        render(&mut out, &saved, ModelDefaults::v24());
        assert!(
            out.contains(r#"<option value="strict" selected>"#),
            "the saved level must come back marked selected:\n{out}"
        );
        assert!(
            !out.contains(r#"<option value="off" selected>"#),
            "exactly one option may be selected:\n{out}"
        );

        // Counterpart: with nothing saved the form must default to `off`, or
        // the page advertises a filter the station is not running.
        let mut fresh = String::new();
        render(&mut fresh, &HashMap::new(), ModelDefaults::v24());
        assert!(
            fresh.contains(r#"<option value="off" selected>"#),
            "with nothing saved the form must show `off`:\n{fresh}"
        );
    }

    #[test]
    fn every_confirmation_level_is_offered_with_the_overlap_it_needs() {
        // The page is where an operator meets this setting, and the interaction
        // that makes it useless — a gentle level at zero overlap — is between
        // two controls in the same section. The advice therefore has to be on
        // the option itself, and derived from the filter rather than typed out,
        // or it drifts the moment a fraction changes.
        let mut out = String::new();
        render(&mut out, &HashMap::new(), ModelDefaults::v24());
        let chunk_secs =
            birdnet_core::detection::pipeline::PipelineConfig::default().chunk_duration_secs;
        for level in [
            ConfirmationLevel::Lenient,
            ConfirmationLevel::Moderate,
            ConfirmationLevel::Balanced,
            ConfirmationLevel::Strict,
        ] {
            let need = level
                .minimum_overlap(chunk_secs)
                .expect("an enabled level has one");
            let expected = if need > 0.0 {
                format!("needs overlap {need} s or more")
            } else {
                "works at any overlap".to_owned()
            };
            assert!(
                out.contains(&format!(r#"<option value="{}""#, level.as_str())),
                "`{}` is missing from the select:\n{out}",
                level.as_str()
            );
            assert!(
                out.contains(&expected),
                "`{}` must be offered with its own advice ({expected}):\n{out}",
                level.as_str()
            );
        }
    }

    #[test]
    fn confidence_default_matches_daemon_constant() {
        // Regression guard for the UI/daemon default drift: with no saved
        // value the form must show exactly the threshold the daemon enforces
        // when `CONFIDENCE` is unset, so the operator never sees an advertised
        // threshold the station does not apply.
        let mut out = String::new();
        render(&mut out, &HashMap::new(), ModelDefaults::v24());
        let expected = format!(
            r#"value="{:.2}""#,
            birdnet_core::config::DEFAULT_CONFIDENCE_THRESHOLD
        );
        assert!(
            out.contains(&expected),
            "confidence field should default to the shared constant ({expected})"
        );
        // And that shared default is BirdNET-Pi's own 0.70, so a station on the
        // defaults keeps what BirdNET-Pi would have kept (not the old 0.75).
        assert!(
            (birdnet_core::config::DEFAULT_CONFIDENCE_THRESHOLD - 0.70).abs() < f32::EPSILON,
            "default confidence should be 0.70"
        );
    }

    #[test]
    fn sensitivity_default_matches_daemon_constant() {
        // Same drift guard for sensitivity: the form must show exactly the value
        // the daemon enforces when `SENSITIVITY` is unset.
        let mut out = String::new();
        render(&mut out, &HashMap::new(), ModelDefaults::v24());
        let expected = format!(
            r#"value="{:.2}""#,
            birdnet_core::config::DEFAULT_SENSITIVITY
        );
        assert!(
            out.contains(&expected),
            "sensitivity field should default to the shared constant ({expected})"
        );
        // And that shared default is BirdNET-Pi's 1.25.
        assert!(
            (birdnet_core::config::DEFAULT_SENSITIVITY - 1.25).abs() < f32::EPSILON,
            "default sensitivity should be 1.25"
        );
    }

    #[test]
    fn v301_detection_section_shows_calibrated_defaults() {
        let mut out = String::new();
        render(&mut out, &HashMap::new(), ModelDefaults::v301());
        assert!(out.contains(r#"value="0.50" placeholder="0.50""#), "{out}");
        assert!(out.contains(r#"value="1.00" placeholder="1.00""#), "{out}");
        assert!(out.contains(r#"value="0.10" placeholder="0.10""#), "{out}");
        assert!(out.contains(r#"value="0.04" placeholder="0.04""#), "{out}");
        assert!(out.contains(r#"value="0" placeholder="0""#), "{out}");
    }
}
