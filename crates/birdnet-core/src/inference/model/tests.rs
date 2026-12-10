use super::scoring::*;
use super::spec::*;
use super::*;

#[allow(
    clippy::cast_precision_loss,
    reason = "test fixtures cast small loop indices to f32"
)]
mod unit_tests {
    use super::*;

    #[test]
    fn sigmoid_at_zero_is_half() {
        let result = sigmoid(0.0);
        assert!((result - 0.5).abs() < 1e-6);
    }

    #[test]
    fn sigmoid_large_positive_is_near_one() {
        let result = sigmoid(10.0);
        assert!(result > 0.999);
    }

    #[test]
    fn sigmoid_large_negative_is_near_zero() {
        let result = sigmoid(-10.0);
        assert!(result < 0.001);
    }

    #[test]
    fn sigmoid_is_monotonic() {
        let values: Vec<f32> = (-50..50).map(|i| sigmoid(i as f32 * 0.1)).collect();
        for i in 1..values.len() {
            assert!(
                values[i] >= values[i - 1],
                "sigmoid not monotonic at index {i}"
            );
        }
    }

    #[test]
    fn default_model_config() {
        let config = ModelConfig::default();
        assert!((config.sensitivity - 1.0).abs() < f32::EPSILON);
        assert!(
            (config.confidence_threshold - crate::config::DEFAULT_CONFIDENCE_THRESHOLD).abs()
                < f32::EPSILON,
            "ModelConfig::default() must not introduce a third confidence \
             threshold alongside the daemon's and the admin form's"
        );
        assert_eq!(config.top_n, 10);
        assert_eq!(config.num_threads, 2);
    }

    #[test]
    fn default_confidence_threshold_is_birdnet_pis_070() {
        // Counter-test for the drift this default used to carry: pin the
        // literal so a change to either the constant or this default has to
        // be deliberate rather than silent.
        assert!(
            (ModelConfig::default().confidence_threshold - 0.70).abs() < f32::EPSILON,
            "expected BirdNET-Pi's out-of-the-box 0.70, got {}",
            ModelConfig::default().confidence_threshold
        );
    }

    #[test]
    fn infer_sample_rate_v24() {
        let shape_48k: &[usize] = &[1, 144_000];
        let rate = match shape_48k {
            [_, n] | [_, _, n] => match *n {
                96_000 => 32_000_u32,
                _ => 48_000_u32,
            },
            _ => 48_000_u32,
        };
        assert_eq!(rate, 48_000);
    }

    #[test]
    fn infer_sample_rate_v30() {
        let shape_32k: &[usize] = &[1, 96_000];
        let rate = match shape_32k {
            [_, n] | [_, _, n] => match *n {
                96_000 => 32_000_u32,
                _ => 48_000_u32,
            },
            _ => 48_000_u32,
        };
        assert_eq!(rate, 32_000);
    }

    #[test]
    fn v24_emits_raw_logits() {
        // V2.4 fixed-shape model needs sigmoid.
        assert_eq!(
            recognised_output_scale(&[1, 144_000]),
            Some(OutputScale::Logit)
        );
        assert_eq!(
            recognised_output_scale(&[1, 1, 144_000]),
            Some(OutputScale::Logit)
        );
    }

    /// Perch v2's tensor is `[-1, 160000]`: 5 s at 32 kHz. Its head is trained
    /// with a softmax, so it is neither V2.4's sigmoid nor V3.0's probability.
    #[test]
    fn perch_emits_softmax_logits() {
        assert_eq!(
            recognised_output_scale(&[1, 160_000]),
            Some(OutputScale::Softmax)
        );
        assert_eq!(
            recognised_output_scale(&[1, 1, 160_000]),
            Some(OutputScale::Softmax)
        );
        assert_eq!(
            recognised_output_scale(&[7, 160_000]),
            Some(OutputScale::Softmax)
        );
    }

    #[test]
    fn v30_fixed_emits_probabilities() {
        // V3.0 fixed shape is already calibrated.
        assert_eq!(
            recognised_output_scale(&[1, 96_000]),
            Some(OutputScale::Probability)
        );
        assert_eq!(
            recognised_output_scale(&[1, 1, 96_000]),
            Some(OutputScale::Probability)
        );
    }

    #[test]
    fn v30_dynamic_emits_probabilities() {
        // V3.0 preview (dynamic) is also already calibrated.
        assert_eq!(
            recognised_output_scale(&[1]),
            Some(OutputScale::Probability)
        );
        assert_eq!(
            recognised_output_scale(&[1, 1]),
            Some(OutputScale::Probability)
        );
        assert_eq!(
            recognised_output_scale(&[1, 1, 1]),
            Some(OutputScale::Probability)
        );
    }

    /// The `output_scale=` field of the `model loaded successfully` log line is
    /// how an operator learns which of the three a classifier uses, and
    /// `docs/book/admin/classifiers.md` names these three words. Nothing else
    /// reads them, so only an exact comparison holds them.
    #[test]
    fn each_output_scale_has_the_name_the_manual_gives_it() {
        assert_eq!(OutputScale::Logit.as_str(), "sigmoid");
        assert_eq!(OutputScale::Probability.as_str(), "probability");
        assert_eq!(OutputScale::Softmax.as_str(), "softmax");
    }

    /// **MMP-11.** An input shape the station does not recognise used to be
    /// read as a V2.4 logit: a 5 s / 32 kHz sigmoid-trained model, or any
    /// model nobody had seen, got a confidence function chosen by elimination,
    /// and its scores meant nothing with no symptom. Without a declared scale
    /// it is now refused, and the refusal names the setting that answers it.
    #[test]
    fn an_unrecognised_shape_without_a_declared_scale_is_refused() {
        for shape in [
            &[1, 999_999][..],
            &[1, 1, 48_000],
            &[1, 128, 4],
            &[100_000],
            &[],
        ] {
            let err = resolve_output_scale(shape, None).expect_err(&format!(
                "{shape:?} must not be given a scale by elimination"
            ));
            assert!(
                matches!(&err, InferenceError::UndeclaredOutputScale(s) if s == shape),
                "{shape:?}: {err:?}"
            );
            let message = err.to_string();
            assert!(message.contains("MODEL_OUTPUT_SCALE"), "{message}");
            assert!(message.contains("MODEL_n_OUTPUT_SCALE"), "{message}");
        }
    }

    /// The counterpart: the shapes this project ships keep the scales they
    /// had, with no declaration. V2.4's `144 000` is now recognised by name
    /// rather than reached as the fallback.
    #[test]
    fn the_shapes_this_project_ships_need_no_declaration() {
        for (shape, want) in [
            (&[1, 144_000][..], OutputScale::Logit),
            (&[1, 1, 144_000], OutputScale::Logit),
            (&[1, 96_000], OutputScale::Probability),
            (&[1, 1, 96_000], OutputScale::Probability),
            (&[1], OutputScale::Probability),
            (&[1, 1], OutputScale::Probability),
            (&[1, 1, 1], OutputScale::Probability),
            (&[1, 160_000], OutputScale::Softmax),
            (&[7, 160_000], OutputScale::Softmax),
        ] {
            assert_eq!(
                resolve_output_scale(shape, None).ok(),
                Some(want),
                "{shape:?}"
            );
        }
    }

    /// A declared scale wins over the shape, for a recognised shape as much
    /// as for an unknown one: the declaration is the operator's knowledge of
    /// the model, the shape only a guess at it.
    #[test]
    fn a_declared_output_scale_wins_over_the_shape() {
        for declared in [
            OutputScale::Logit,
            OutputScale::Probability,
            OutputScale::Softmax,
        ] {
            for shape in [
                &[1, 999_999][..],
                &[1, 144_000],
                &[1, 96_000],
                &[1, 160_000],
            ] {
                assert_eq!(
                    resolve_output_scale(shape, Some(declared)).ok(),
                    Some(declared),
                    "{shape:?} declared {declared:?}"
                );
            }
        }
    }

    /// The names `MODEL_OUTPUT_SCALE` takes, and the log's name for a logit.
    #[test]
    fn a_declared_output_scale_parses_from_its_setting() {
        assert_eq!(OutputScale::parse("logit"), Some(OutputScale::Logit));
        assert_eq!(OutputScale::parse(" Sigmoid "), Some(OutputScale::Logit));
        assert_eq!(
            OutputScale::parse("PROBABILITY"),
            Some(OutputScale::Probability)
        );
        assert_eq!(OutputScale::parse("softmax"), Some(OutputScale::Softmax));
        assert_eq!(OutputScale::parse("prob"), None);
        assert_eq!(OutputScale::parse(""), None);
    }

    /// The MMP-11 acceptance gate at load: `tiny_custom_waveform_test.onnx`
    /// declares `[1, 48_000]`, a waveform shape none of the three scales is
    /// known for. It is refused unless a scale is declared, and loads under
    /// the declared one when it is.
    #[test]
    fn loading_a_model_of_an_unrecognised_shape_needs_a_declared_scale() {
        let custom: &[u8] = include_bytes!("../../testdata/tiny_custom_waveform_test.onnx");
        let labels = || {
            let names: Vec<String> = (0..11).map(|i| format!("Sp{i}_Bird {i}")).collect();
            LabelSet::parse(&names.join("\n")).expect("labels")
        };
        let refused = BirdNetModel::load_from_bytes(custom, labels(), ModelConfig::default());
        assert!(
            matches!(refused, Err(InferenceError::UndeclaredOutputScale(_))),
            "an unrecognised shape loaded without a declared scale: {:?}",
            refused.map(|m| m.output_scale())
        );

        let declared = BirdNetModel::load_from_bytes(
            custom,
            labels(),
            ModelConfig {
                output_scale: Some(OutputScale::Softmax),
                ..ModelConfig::default()
            },
        )
        .expect("a declared scale makes it loadable");
        assert_eq!(declared.output_scale(), OutputScale::Softmax);
    }

    #[test]
    fn model_not_found_returns_error() {
        let labels = LabelSet::from_entries(vec![("Test_species".into(), "Test Species".into())]);
        let result = BirdNetModel::load(
            Path::new("/nonexistent/model.onnx"),
            labels,
            ModelConfig::default(),
        );
        assert!(matches!(result, Err(InferenceError::NotFound(_))));
    }

    // ─── BirdNetModel instance methods — driven by tiny embedded ONNX models ──
    //
    // Mutation testing surfaced ~30 surviving mutants on `BirdNetModel`
    // instance methods (`input_shape`, `infer_sample_rate`, getters,
    // setters, `predict`) because no test built an instance — every call
    // went through `BirdNetModel::load(path)` which the suite never
    // exercised. Embedding two ~220-byte ONNX models (a fixed `[1, 144_000]`
    // V2.4-style and a fixed `[1, 96_000]` V3.0-style) lets us drive these
    // methods directly without needing the real 541 MB BirdNET+ model on
    // disk. The models compute a trivial Slice — their *behaviour* is not
    // what we test; only that `BirdNetModel` can load them, expose the
    // right input-shape contract, and round-trip the config setters.
    //
    // Generated once via Python's `onnx` library and checked in.

    const TINY_V24_MODEL: &[u8] = include_bytes!("../../testdata/tiny_v24_test.onnx");
    const TINY_V30_MODEL: &[u8] = include_bytes!("../../testdata/tiny_v30_test.onnx");
    /// Perch-shaped: input `[1, 160000]`, output `label` `[1, 11]` = the first 11
    /// samples. (Generated like the V2.4 one: a single `Slice` node, ONNX opset 13.)
    const TINY_PERCH_MODEL: &[u8] = include_bytes!("../../testdata/tiny_perch_test.onnx");
    const TINY_DYNAMIC_MODEL: &[u8] = include_bytes!("../../testdata/tiny_dynamic_test.onnx");

    fn tiny_labels() -> LabelSet {
        LabelSet::from_entries(
            (0..11)
                .map(|i| (format!("Species_{i}"), format!("Bird {i}")))
                .collect(),
        )
    }

    fn load_tiny_v24() -> BirdNetModel {
        BirdNetModel::load_from_bytes(TINY_V24_MODEL, tiny_labels(), ModelConfig::default())
            .expect("tiny V2.4 model loads")
    }

    fn load_tiny_v30() -> BirdNetModel {
        BirdNetModel::load_from_bytes(TINY_V30_MODEL, tiny_labels(), ModelConfig::default())
            .expect("tiny V3.0 model loads")
    }

    #[test]
    fn loaded_v24_model_reports_144k_input_shape() {
        let m = load_tiny_v24();
        // [1, 144_000] is the V2.4 contract.
        let shape = m.input_shape();
        assert_eq!(shape, &[1usize, 144_000][..]);
    }

    #[test]
    fn loaded_v30_model_reports_96k_input_shape() {
        let m = load_tiny_v30();
        assert_eq!(m.input_shape(), &[1usize, 96_000][..]);
    }

    #[test]
    fn loaded_v24_model_infers_48khz_sample_rate() {
        let m = load_tiny_v24();
        assert_eq!(m.infer_sample_rate(), 48_000);
    }

    #[test]
    fn loaded_v30_model_infers_32khz_sample_rate() {
        let m = load_tiny_v30();
        assert_eq!(m.infer_sample_rate(), 32_000);
    }

    #[test]
    fn loaded_v24_model_recommends_144k_chunk_samples() {
        let m = load_tiny_v24();
        assert_eq!(m.recommended_chunk_samples(), 144_000);
    }

    #[test]
    fn loaded_v30_model_recommends_96k_chunk_samples() {
        let m = load_tiny_v30();
        assert_eq!(m.recommended_chunk_samples(), 96_000);
    }

    #[test]
    fn loaded_v24_model_recommends_3s_chunk_secs() {
        let m = load_tiny_v24();
        // 144_000 / 48_000 = 3.0 s exactly.
        let secs = m.recommended_chunk_secs();
        assert!((secs - 3.0).abs() < 1e-6, "got {secs}");
    }

    #[test]
    fn loaded_v30_model_recommends_3s_chunk_secs() {
        let m = load_tiny_v30();
        // 96_000 / 32_000 = 3.0 s exactly.
        let secs = m.recommended_chunk_secs();
        assert!((secs - 3.0).abs() < 1e-6, "got {secs}");
    }

    /// V2.4 declares `[1, 144_000]`, and 144 000 is exactly 48 000 × 3 — a
    /// count of audio samples. So it is a waveform model, like V3.0.
    ///
    /// # What this test used to say, and why it was changed
    ///
    /// It asserted the opposite, and its reason was: *"`expects_raw_audio` is
    /// `infer_sample_rate() == 32_000`. V2.4 is 48 kHz, so this must be
    /// false."* That restates the implementation rather than a fact about the
    /// model — it would have held for any rule of that shape, including the
    /// wrong one it was pinning. It is why nothing caught a 48 kHz model being
    /// sent a mel spectrogram zero-padded across three-quarters of its input
    /// tensor: the only test of the routing agreed with the routing by
    /// construction.
    ///
    /// The assertion now names the property — a declared length that is a
    /// sample count means a waveform model — so it would fail if the
    /// derivation regressed to a sample-rate comparison, which is exactly the
    /// mutation run against it.
    #[test]
    fn loaded_v24_model_expects_raw_audio_because_its_input_is_a_sample_count() {
        let m = load_tiny_v24();
        let spec = m.input_spec();
        assert_eq!(
            spec.window_samples,
            spec.sample_rate as usize * 3,
            "144 000 at 48 kHz is three seconds of samples, not a mel layout"
        );
        assert!(
            m.expects_raw_audio(),
            "a model whose declared input is a sample count takes the waveform"
        );
    }

    /// A 96 000-sample window whose first eleven values are `head` (the tiny V3.0
    /// model returns `audio[i]` at output `i`) and the rest zero.
    fn window_with(head: &[f32]) -> Vec<f32> {
        let mut w = vec![0.0_f32; 96_000];
        w[..head.len()].copy_from_slice(head);
        w
    }

    fn run_window(m: &mut BirdNetModel, head: &[f32]) -> ChunkPrediction {
        m.predict_chunk(&window_with(head), "2026-11-01", "06:00:00", 0.0, 3.0, 44)
            .expect("the tiny V3.0 model infers")
    }

    /// The reason this exists: the classifier reports only what cleared its
    /// threshold and fits the top-N cut, so a species it scored 0.40 is absent
    /// from the result, and "what did this model score it" had no answer.
    #[test]
    fn every_class_the_window_scored_is_kept_not_only_the_reported_ones() {
        let config = ModelConfig {
            confidence_threshold: 0.70,
            ..ModelConfig::default()
        };
        let mut m =
            BirdNetModel::load_from_bytes(TINY_V30_MODEL, tiny_labels(), config).expect("loads");
        let out = run_window(&mut m, &[0.10, 0.95, 0.40, 0.88]);
        let reported: Vec<_> = out
            .detections
            .iter()
            .map(|d| d.scientific_name.as_str())
            .collect();
        assert_eq!(
            reported,
            ["Species_1", "Species_3"],
            "only 0.95 and 0.88 clear 0.70"
        );
        // Not reported, still scored.
        assert_eq!(m.score_of_last_window("Species_2"), ClassScore::Score(0.40));
        assert_eq!(m.score_of_last_window("Species_0"), ClassScore::Score(0.10));
        assert_eq!(m.score_of_last_window("Species_1"), ClassScore::Score(0.95));
        // A class the window scored exactly zero is a score of zero.
        assert_eq!(m.score_of_last_window("Species_9"), ClassScore::Score(0.0));
    }

    /// What a row says (`Confidence`) and what this reports for the same
    /// species must be the same number, or the lead classifier's answer on the
    /// card would disagree with the row beside it.
    #[test]
    fn a_reported_detection_and_its_kept_score_are_the_same_number() {
        let config = ModelConfig {
            confidence_threshold: 0.30,
            ..ModelConfig::default()
        };
        let mut m =
            BirdNetModel::load_from_bytes(TINY_V30_MODEL, tiny_labels(), config).expect("loads");
        let out = run_window(&mut m, &[0.35, 0.95, 0.40, 0.88, 0.5, 0.31]);
        assert!(out.detections.len() >= 5, "{:?}", out.detections.len());
        for d in &out.detections {
            assert_eq!(
                m.score_of_last_window(&d.scientific_name),
                ClassScore::Score(d.confidence),
                "{}",
                d.scientific_name
            );
        }
    }

    #[test]
    fn a_name_the_model_has_no_class_for_is_no_class_and_so_is_everything_before_a_window() {
        let mut m = load_tiny_v30();
        assert_eq!(
            m.score_of_last_window("Species_3"),
            ClassScore::NoClass,
            "no window yet"
        );
        run_window(&mut m, &[0.9]);
        assert_eq!(m.score_of_last_window("Turdus merula"), ClassScore::NoClass);
    }

    #[test]
    fn a_non_finite_output_is_unusable_and_not_a_score_of_zero() {
        let mut m = load_tiny_v30();
        run_window(&mut m, &[0.9, 0.9, 0.9, 0.9, f32::NAN]);
        assert_eq!(m.score_of_last_window("Species_4"), ClassScore::Unusable);
        assert_eq!(m.score_of_last_window("Species_3"), ClassScore::Score(0.9));
        assert_eq!(m.last_non_finite_scores(), 1);
    }

    #[test]
    fn a_label_file_that_repeats_a_name_scores_it_as_its_best_class() {
        let mut entries: Vec<(String, String)> = (0..11)
            .map(|i| (format!("Species_{i}"), format!("Bird {i}")))
            .collect();
        entries[6].0 = "Species_2".to_owned();
        let mut m = BirdNetModel::load_from_bytes(
            TINY_V30_MODEL,
            LabelSet::from_entries(entries),
            ModelConfig::default(),
        )
        .expect("loads");
        run_window(&mut m, &[0.0, 0.0, 0.40, 0.0, 0.0, 0.0, 0.80]);
        assert_eq!(m.score_of_last_window("Species_2"), ClassScore::Score(0.80));
        // And a name only one class carries is unaffected by the other.
        assert_eq!(m.score_of_last_window("Species_6"), ClassScore::NoClass);
    }

    /// Scores are those of the last window. If a window did not replace them, a
    /// classifier that failed would answer with the previous window's numbers.
    #[test]
    fn the_next_window_replaces_the_scores_it_does_not_add_to_them() {
        let mut m = load_tiny_v30();
        run_window(&mut m, &[0.9, 0.2]);
        assert_eq!(m.score_of_last_window("Species_0"), ClassScore::Score(0.9));
        run_window(&mut m, &[0.1, 0.8]);
        assert_eq!(m.score_of_last_window("Species_0"), ClassScore::Score(0.1));
        assert_eq!(m.score_of_last_window("Species_1"), ClassScore::Score(0.8));
    }

    #[test]
    fn a_logit_model_s_kept_score_goes_through_the_same_sigmoid_as_its_detections() {
        // V2.4 shape: raw logits mapped by sigmoid(slope × logit).
        let config = ModelConfig {
            confidence_threshold: 0.01,
            sensitivity: 1.25,
            ..ModelConfig::default()
        };
        let mut m =
            BirdNetModel::load_from_bytes(TINY_V24_MODEL, tiny_labels(), config).expect("loads");
        let mut w = vec![0.0_f32; 144_000];
        w[0] = 2.0;
        w[1] = -3.0;
        let out = m
            .predict_chunk(&w, "2026-11-01", "06:00:00", 0.0, 3.0, 44)
            .expect("the tiny V2.4 model infers");
        let expected = compute_confidence(2.0, 1.25, false);
        assert_eq!(
            m.score_of_last_window("Species_0"),
            ClassScore::Score(expected)
        );
        assert!(expected > 0.8 && expected < 1.0, "{expected}");
        let d0 = out
            .detections
            .iter()
            .find(|d| d.scientific_name == "Species_0")
            .expect("reported");
        assert_eq!(
            m.score_of_last_window("Species_0"),
            ClassScore::Score(d0.confidence)
        );
    }

    /// The whole path for a Perch-shaped model: loaded, recognised, and every
    /// number it reports a share of the window's softmax, not a sigmoid.
    #[test]
    fn a_perch_shaped_model_reports_softmax_shares_end_to_end() {
        let config = ModelConfig {
            confidence_threshold: 0.5,
            sensitivity: 1.25,
            ..ModelConfig::default()
        };
        let mut m = BirdNetModel::load_from_bytes(TINY_PERCH_MODEL, tiny_labels(), config)
            .expect("the tiny Perch-shaped model loads");
        assert_eq!(m.output_scale(), OutputScale::Softmax);
        assert!(!m.is_probability_output());
        // Eleven classes. Class 3 is far above the rest, which sit at zero.
        let mut w = vec![0.0_f32; 160_000];
        w[3] = 8.0;
        let out = m
            .predict_chunk(&w, "2026-11-01", "06:00:00", 0.0, 5.0, 44)
            .expect("infers");
        let want = 8.0_f32.exp() / (8.0_f32.exp() + 10.0);
        assert_eq!(
            out.detections.len(),
            1,
            "one class holds the window: {:?}",
            out.detections
        );
        assert_eq!(out.detections[0].scientific_name, "Species_3");
        assert!((out.detections[0].confidence - want).abs() < 1e-6);
        // The sigmoid this replaced would have called all eleven present:
        // sigmoid(0.75 × 0) is 0.5 and sigmoid(0.75 × 8) is 0.998.
        let zero_share = 1.0 / (8.0_f32.exp() + 10.0);
        match m.score_of_last_window("Species_0") {
            ClassScore::Score(s) => assert!(
                (s - zero_share).abs() < 1e-7,
                "a class at zero holds {zero_share} of the window, not {s}"
            ),
            other => panic!("expected a score, got {other:?}"),
        }
        assert_eq!(
            m.score_of_last_window("Species_3"),
            ClassScore::Score(out.detections[0].confidence),
            "the kept score and the reported detection are one number"
        );
    }

    #[test]
    fn loaded_v30_model_expects_raw_audio() {
        // V3.0 is 32 kHz → raw audio path.
        let m = load_tiny_v30();
        assert!(m.expects_raw_audio());
    }

    /// **The counterpart the other two could not provide.** Both models this
    /// project ships take the waveform, so every assertion on
    /// `expects_raw_audio` was `assert!(…)` and the method could have been the
    /// constant `true` without a single test noticing — which is what
    /// `cargo-mutants` reported: `replace BirdNetModel::expects_raw_audio ->
    /// bool with true`, surviving.
    ///
    /// `tiny_mel_test.onnx` exists for this: a 179-byte classifier that
    /// *declares* a mel input, `[1, 128, 4]`. It is built to be **loaded**, not
    /// inferred against — no mel classifier exists in this project yet, so
    /// there is nothing to feed it — and loading is all this predicate reads.
    /// Regenerate it with:
    ///
    /// ```text
    /// import onnx, numpy as np
    /// from onnx import helper, TensorProto, numpy_helper
    /// inp = helper.make_tensor_value_info("input", TensorProto.FLOAT, [1, 128, 4])
    /// out = helper.make_tensor_value_info("predictions", TensorProto.FLOAT, [1, 4])
    /// node = helper.make_node("ReduceMax", ["input", "axes"], ["predictions"], keepdims=0)
    /// axes = numpy_helper.from_array(np.array([1], dtype=np.int64), name="axes")
    /// g = helper.make_graph([node], "tiny_mel_test", [inp], [out], initializer=[axes])
    /// m = helper.make_model(g, producer_name="birdnet-test",
    ///                       opset_imports=[helper.make_opsetid("", 18)])
    /// m.ir_version = 8
    /// onnx.checker.check_model(m)
    /// onnx.save(m, "crates/birdnet-core/src/testdata/tiny_mel_test.onnx")
    /// ```
    ///
    /// Observed failing with `expects_raw_audio` replaced by the constant
    /// `true`, which is the reported mutant: the assertion below went red while
    /// the two above stayed green.
    #[test]
    fn a_model_declaring_a_mel_input_does_not_expect_raw_audio() {
        let labels: Vec<String> = (0..4).map(|i| format!("Sp{i}_Bird {i}")).collect();
        let set = super::LabelSet::parse(&labels.join("\n")).expect("labels");
        // Its shape is none the station knows a scale for (MMP-11), so one is
        // declared; this test is about the input format, not the scale.
        let err = super::BirdNetModel::load_from_bytes(
            include_bytes!("../../testdata/tiny_mel_test.onnx"),
            set,
            super::ModelConfig {
                output_scale: Some(super::OutputScale::Logit),
                ..super::ModelConfig::default()
            },
        )
        .expect_err("a mel-spectrogram classifier must be explicitly refused at load time");
        assert!(
            matches!(err, super::InferenceError::Shape(ref msg) if msg.contains("mel spectrogram")),
            "expected explicit mel-spectrogram rejection, got: {err}"
        );
    }

    /// The two fixtures for MMP-18, each 11 classes whose scores are the
    /// input's first 11 values (`Reshape` to `[1, 96 000]`, then `Slice`):
    /// `tiny_rank3_test.onnx` declares a `[1, 1, 96 000]` float input, and
    /// `tiny_fp16_test.onnx` a `[1, 96 000]` float16 input and output. Made
    /// with onnx 1.23.2:
    ///
    /// ```text
    /// import numpy as np, onnx
    /// from onnx import helper, TensorProto, numpy_helper
    /// def save(name, elem, in_shape):
    ///     inp = helper.make_tensor_value_info("input", elem, in_shape)
    ///     out = helper.make_tensor_value_info("predictions", elem, [1, 11])
    ///     c = lambda n, v: numpy_helper.from_array(np.array(v, dtype=np.int64), name=n)
    ///     nodes = [helper.make_node("Reshape", ["input", "shape"], ["flat"]),
    ///              helper.make_node("Slice", ["flat", "starts", "ends", "axes"], ["predictions"])]
    ///     g = helper.make_graph(nodes, name, [inp], [out], initializer=[
    ///         c("shape", [1, 96000]), c("starts", [0]), c("ends", [11]), c("axes", [1])])
    ///     m = helper.make_model(g, producer_name="birdnet-test",
    ///                           opset_imports=[helper.make_opsetid("", 18)])
    ///     m.ir_version = 8
    ///     onnx.checker.check_model(m)
    ///     onnx.save(m, f"crates/birdnet-core/src/testdata/{name}.onnx")
    /// save("tiny_rank3_test", TensorProto.FLOAT, [1, 1, 96000])
    /// save("tiny_fp16_test", TensorProto.FLOAT16, [1, 96000])
    /// ```
    ///
    /// `tiny_fp16_out_test.onnx` is the float-input graph with a
    /// `Cast(to=FLOAT16)` after the `Slice`, and a float16 `predictions`.
    fn eleven_labels() -> super::LabelSet {
        let labels: Vec<String> = (0..11).map(|i| format!("Sp{i}_Bird {i}")).collect();
        super::LabelSet::parse(&labels.join("\n")).expect("labels")
    }

    /// MMP-18: a model whose input is `[1, 1, N]` passes the shape code
    /// (`expected_input_length` accepts it) and was then handed a `[1, N]`
    /// tensor, which ONNX Runtime refused on every window ("Invalid rank for
    /// input: input Got: 2 Expected: 3"), so a model that loaded cleanly
    /// became a failing classifier at its first recording.
    #[test]
    fn a_rank_three_waveform_model_is_fed_a_rank_three_tensor() {
        let mut m = super::BirdNetModel::load_from_bytes(
            include_bytes!("../../testdata/tiny_rank3_test.onnx"),
            eleven_labels(),
            super::ModelConfig {
                confidence_threshold: 0.5,
                ..super::ModelConfig::default()
            },
        )
        .expect("the rank-3 fixture loads");
        let mut audio = vec![0.0_f32; 96_000];
        audio[0] = 0.9;
        let p = m
            .predict_chunk(&audio, "2026-05-19", "09:00:00", 0.0, 3.0, 20)
            .expect("a [1, 1, N] model answers a window");
        assert_eq!(p.detections.len(), 1, "{:?}", p.detections);
        assert_eq!(p.detections[0].scientific_name, "Sp0");
        assert!(
            (p.detections[0].confidence - 0.9).abs() < 1e-6,
            "{:?}",
            p.detections
        );
    }

    /// MMP-18: a model with float16 input or output loaded, then failed every
    /// window ("Unexpected input data type. Actual: (tensor(float)), expected:
    /// (tensor(float16))"). The station feeds and reads `f32` only, so such a
    /// model is refused when it is loaded, where the journal and `--doctor`
    /// say so, not reported as a classifier that fails at run time.
    #[test]
    fn a_model_with_float16_input_is_refused_when_loaded() {
        let err = super::BirdNetModel::load_from_bytes(
            include_bytes!("../../testdata/tiny_fp16_test.onnx"),
            eleven_labels(),
            super::ModelConfig::default(),
        )
        .expect_err("a float16 model must be refused at load");
        let msg = err.to_string();
        assert!(msg.contains("input is f16") && msg.contains("f32"), "{msg}");
    }

    /// MMP-18, the output half: float input and float16 class scores. The
    /// scores are read as `f32`, which failed every window ("cannot extract
    /// logits"). Observed failing with `refuse_non_f32_class_output`'s call
    /// removed from `load_from_bytes`: the model loaded.
    #[test]
    fn a_model_with_float16_scores_is_refused_when_loaded() {
        let err = super::BirdNetModel::load_from_bytes(
            include_bytes!("../../testdata/tiny_fp16_out_test.onnx"),
            eleven_labels(),
            super::ModelConfig::default(),
        )
        .expect_err("float16 scores must be refused at load");
        let msg = err.to_string();
        assert!(msg.contains("class scores are f16"), "{msg}");
    }

    #[test]
    fn loaded_v24_model_emits_logits_not_probabilities() {
        // [1, 144_000] is V2.4 territory → raw logits, needs sigmoid.
        let m = load_tiny_v24();
        assert!(!m.is_probability_output());
    }

    #[test]
    fn loaded_v30_model_emits_probabilities() {
        // [1, 96_000] is V3.0 fixed → already-calibrated probabilities.
        let m = load_tiny_v30();
        assert!(m.is_probability_output());
    }

    #[test]
    fn set_sensitivity_persists() {
        let mut m = load_tiny_v24();
        let before = m.config().sensitivity;
        m.set_sensitivity(before + 0.5);
        let after = m.config().sensitivity;
        assert!(
            (after - (before + 0.5)).abs() < 1e-6,
            "set_sensitivity did not persist: before={before}, after={after}"
        );
    }

    #[test]
    fn set_confidence_threshold_persists() {
        let mut m = load_tiny_v24();
        let before = m.config().confidence_threshold;
        m.set_confidence_threshold(before + 0.1);
        let after = m.config().confidence_threshold;
        assert!(
            (after - (before + 0.1)).abs() < 1e-6,
            "set_confidence_threshold did not persist: before={before}, after={after}"
        );
    }

    #[test]
    fn loaded_v24_model_labels_count_matches() {
        let m = load_tiny_v24();
        assert_eq!(m.labels().len(), 11);
    }

    #[test]
    fn debug_format_is_non_empty() {
        // Pins the Debug impl so a mutation that replaces it with
        // `Ok(Default::default())` (an empty string) fails the assertion.
        let m = load_tiny_v24();
        let s = format!("{m:?}");
        assert!(s.contains("BirdNetModel"));
        assert!(s.contains("labels_count"));
    }

    #[test]
    fn warns_once_only_on_label_count_mismatch() {
        // Matched counts never warn.
        assert!(!BirdNetModel::should_warn_label_count_mismatch(
            6522, 6522, false
        ));
        // A mismatch on the first encounter warns...
        assert!(BirdNetModel::should_warn_label_count_mismatch(
            6522, 100, false
        ));
        // ...but not once the latch is already set (warn-once).
        assert!(!BirdNetModel::should_warn_label_count_mismatch(
            6522, 100, true
        ));
        // A matched count with the latch set still never warns.
        assert!(!BirdNetModel::should_warn_label_count_mismatch(
            6522, 6522, true
        ));
    }

    /// Observed failing with `> 0` mutated to `>= 0` (an all-finite chunk
    /// warned and latched) and to `< 0` (a NaN chunk never warned) — the two
    /// mutants CI's cargo-mutants run found surviving in the inline branch.
    #[test]
    fn warns_once_only_on_a_non_finite_score() {
        let clean = [0.1_f32, -2.0, 7.5];
        let damaged = [0.1_f32, f32::NAN, f32::INFINITY];
        assert_eq!(BirdNetModel::non_finite_to_warn(&clean, false), None);
        assert_eq!(BirdNetModel::non_finite_to_warn(&damaged, false), Some(2));
        assert_eq!(BirdNetModel::non_finite_to_warn(&damaged, true), None);
    }

    /// Each chunk is stamped with the moment it was heard, not the moment its
    /// recording began.
    ///
    /// A 15-second segment is five 3-second chunks. Stamping all five with the
    /// file's start second made them identical in every field the UI shows —
    /// `chunk_offset_secs` is the only thing that differed and the detections
    /// API does not expose it — so one continuous song read as five duplicate
    /// detections. It also put five simultaneous detections into
    /// `detection_timestamp`, which every time-bucketed analytic groups on.
    ///
    /// BirdNET-Pi has always added the offset here (`Detection.__init__`:
    /// `file_date + timedelta(seconds=self.start)`), so before this the same
    /// `detections` table held imported rows on one convention and natively
    /// recorded rows on another.
    #[test]
    fn predict_stamps_each_chunk_with_its_own_time() {
        let mut m = load_tiny_v30();
        m.set_confidence_threshold(0.0);
        let audio = vec![0.5_f32; 96_000];

        let stamps: Vec<(String, String, f32)> = [0.0_f32, 3.0, 6.0, 9.0, 12.0]
            .iter()
            .map(|&start| {
                let d = m
                    .predict(&audio, "2026-03-11", "08:30:00", start, start + 3.0, 11)
                    .expect("predict");
                (d[0].date.clone(), d[0].time.clone(), d[0].start)
            })
            .collect();

        assert_eq!(
            stamps,
            vec![
                ("2026-03-11".to_string(), "08:30:00".to_string(), 0.0),
                ("2026-03-11".to_string(), "08:30:03".to_string(), 3.0),
                ("2026-03-11".to_string(), "08:30:06".to_string(), 6.0),
                ("2026-03-11".to_string(), "08:30:09".to_string(), 9.0),
                ("2026-03-11".to_string(), "08:30:12".to_string(), 12.0),
            ],
            "five chunks of one segment must carry five distinct times"
        );
    }

    /// A segment recorded across midnight puts its later chunks on the next day.
    #[test]
    fn predict_rolls_the_date_when_a_chunk_crosses_midnight() {
        let mut m = load_tiny_v30();
        m.set_confidence_threshold(0.0);
        let audio = vec![0.5_f32; 96_000];
        let d = m
            .predict(&audio, "2026-03-11", "23:59:55", 9.0, 12.0, 11)
            .expect("predict");
        assert_eq!(d[0].date, "2026-03-12");
        assert_eq!(d[0].time, "00:00:04");
    }

    /// An unparseable filename timestamp is passed through, never invented.
    #[test]
    fn predict_leaves_an_unparseable_timestamp_alone() {
        let mut m = load_tiny_v30();
        m.set_confidence_threshold(0.0);
        let audio = vec![0.5_f32; 96_000];
        let d = m
            .predict(&audio, "not-a-date", "25:99:99", 6.0, 9.0, 11)
            .expect("predict");
        assert_eq!(d[0].date, "not-a-date");
        assert_eq!(d[0].time, "25:99:99");
    }

    #[test]
    fn predict_returns_top_n_detections() {
        // The V3.0 tiny model has TWO outputs: `embeddings` (all
        // zeros, idx 0) and `predictions` (slice of the input, idx 1).
        // BirdNetModel::predict selects outputs[1] when len > 1, so a
        // mutation that flips that comparison would silently start
        // reading embeddings instead — i.e. all zeros, which clamp
        // to confidence 0.0 on the probability path. We assert the
        // observed confidence is roughly 0.5 (the constant we feed
        // in) so that wrong-output mutation fails.
        let mut m = load_tiny_v30(); // probability-output path
        m.set_confidence_threshold(0.0); // accept everything
        let audio = vec![0.5_f32; 96_000];
        let detections = m
            .predict(&audio, "2026-05-19", "09:00:00", 0.0, 3.0, 20)
            .expect("predict should not error on a constant input");
        assert!(
            !detections.is_empty(),
            "predict returned no detections — likely a body-replacement mutation"
        );
        assert!(detections.len() <= 10);
        // Date/time/week round-trip from our args.
        assert_eq!(detections[0].date, "2026-05-19");
        assert_eq!(detections[0].time, "09:00:00");
        assert_eq!(detections[0].week, 20);
        // Confidence must be 0.5 (the input value, clamped through the
        // probability-output branch). If predict() picked outputs[0]
        // (embeddings = zeros) instead of outputs[1] (predictions =
        // slice of input), the confidence would be 0.0 → assertion
        // catches the `outputs.len() > 1` mutation flip.
        for d in &detections {
            assert!(
                (d.confidence - 0.5).abs() < 1e-4,
                "expected confidence ~0.5 from the predictions output; got {} \
                 (suggests the V3.0 model's second output was not selected)",
                d.confidence
            );
        }
    }

    #[test]
    fn dynamic_shape_model_substitutes_one_for_symbolic_dims() {
        // Loads a model whose input has a symbolic batch dim
        // (`dim_param = "batch"`). ort reports symbolic dims as `-1`
        // in the extracted shape; `extract_input_shape` must
        // substitute 1 for any non-positive dim. It declares `[batch, 1, 11]`,
        // a shape with no known output scale (MMP-11), so one is declared;
        // the scale is not what this test is about.
        let m = BirdNetModel::load_from_bytes(
            TINY_DYNAMIC_MODEL,
            tiny_labels(),
            ModelConfig {
                output_scale: Some(OutputScale::Logit),
                ..ModelConfig::default()
            },
        )
        .expect("dynamic-shape model loads");
        let shape = m.input_shape();
        for (i, &d) in shape.iter().enumerate() {
            assert!(
                d >= 1,
                "input_shape dim {i} is {d}; extract_input_shape failed to substitute 1 for a non-positive dim"
            );
        }
    }

    // ─── dim_to_usize: pure helper extracted to make d=0 testable ──────
    //
    // ort emits `-1` for symbolic dims, never `0`. That means the
    // inline `d > 0` check used to be an "equivalent mutant" target
    // for the `> → >=` mutation: the only input that differentiates
    // them (`d == 0`) never actually occurs in shapes ort returns.
    // Factoring out the pure helper lets us test the boundary
    // directly so the mutation fails an assertion.

    #[test]
    fn dim_to_usize_positive_passes_through() {
        assert_eq!(dim_to_usize(144_000), 144_000);
        assert_eq!(dim_to_usize(96_000), 96_000);
        assert_eq!(dim_to_usize(1), 1);
    }

    #[test]
    fn dim_to_usize_zero_substitutes_one() {
        // Pins the boundary that the `>` vs `>=` mutation would flip.
        // Original `d > 0` says 0 is not positive → substitute 1.
        // Mutated `d >= 0` would let 0 through → return 0.
        assert_eq!(dim_to_usize(0), 1);
    }

    #[test]
    fn dim_to_usize_negative_substitutes_one() {
        // ONNX symbolic dim convention.
        assert_eq!(dim_to_usize(-1), 1);
        assert_eq!(dim_to_usize(-99), 1);
        assert_eq!(dim_to_usize(i64::MIN), 1);
    }

    /// V2.4-style model has exactly one output. The `outputs.len() > 1`
    /// check on the V3.0 / V2.4 selector must pick `outputs[0]` here;
    /// a mutation `> → >=` would pick `outputs[1]` instead and the
    /// runtime would either panic (out of bounds) or fail
    /// `try_extract_tensor` → `predict` returns an error. Either way
    /// the assertion below fails.
    #[test]
    fn predict_on_v24_model_with_single_output_selects_index_zero() {
        let mut m = load_tiny_v24();
        m.set_confidence_threshold(0.0); // accept everything
        let audio = vec![0.5_f32; 144_000];
        let detections = m
            .predict(&audio, "2026-05-19", "09:00:00", 0.0, 3.0, 20)
            .expect("predict on V2.4 (single output) must not panic");
        // 11 labels × sigmoid(0.5) ≈ 0.622 (V2.4 is the logit path).
        // top_n defaults to 10; expect a non-empty result.
        assert!(
            !detections.is_empty(),
            "predict returned no detections from V2.4 model — likely an out-of-bounds output selection"
        );
        // sigmoid(sensitivity=1.0 * raw=0.5) = 1/(1+e^-0.5) ≈ 0.6225
        for d in &detections {
            assert!(
                (d.confidence - 0.6224).abs() < 1e-3,
                "expected V2.4 confidence ~0.6225 from sigmoid(0.5); got {} \
                 (suggests outputs[1] was read instead of outputs[0])",
                d.confidence
            );
        }
    }

    #[test]
    fn inference_error_display_includes_payload() {
        let e = InferenceError::NotFound("/tmp/x.onnx".into());
        let s = format!("{e}");
        assert!(s.contains("/tmp/x.onnx"), "got: {s}");

        let e = InferenceError::Model("bad opset".into());
        assert!(format!("{e}").contains("bad opset"));

        let e = InferenceError::Runtime("op failed".into());
        assert!(format!("{e}").contains("op failed"));

        let e = InferenceError::Shape("rank mismatch".into());
        assert!(format!("{e}").contains("rank mismatch"));
    }

    #[test]
    fn inference_error_is_std_error() {
        // Pin that the type implements std::error::Error so it composes
        // with `?` / `Box<dyn Error>` upstream. Returning the wrong
        // variant from a function would be caught by Display tests
        // above; this one just pins the trait bound.
        fn assert_error<E: std::error::Error>(_: &E) {}
        let e = InferenceError::NotFound("x".into());
        assert_error(&e);
    }

    // ─── Chunking math ────────────────────────────────────────────────────
    //
    // The V3.0 preview daemon-chunking bug (52 % → 72 %) and the
    // is_probability_output regression (sigmoid-on-probabilities → 52 % vs
    // 93 %) lived in this module and shipped despite the prior test suite.
    // The tests below pin every cell in the model-family decision table so
    // the same class of incorrect mapping fails an assertion the next time.

    #[test]
    fn infer_sample_rate_from_shape_v24_fixed() {
        assert_eq!(infer_sample_rate_from_shape(&[1, 144_000]), 48_000);
        assert_eq!(infer_sample_rate_from_shape(&[1, 1, 144_000]), 48_000);
    }

    #[test]
    fn infer_sample_rate_from_shape_v30_fixed() {
        assert_eq!(infer_sample_rate_from_shape(&[1, 96_000]), 32_000);
        assert_eq!(infer_sample_rate_from_shape(&[1, 1, 96_000]), 32_000);
    }

    #[test]
    fn infer_sample_rate_from_shape_dynamic_is_v30() {
        // Dynamic (V3.0 preview) input shape: all dims become 1.
        assert_eq!(infer_sample_rate_from_shape(&[1]), 32_000);
        assert_eq!(infer_sample_rate_from_shape(&[1, 1]), 32_000);
        assert_eq!(infer_sample_rate_from_shape(&[1, 1, 1]), 32_000);
    }

    #[test]
    fn infer_sample_rate_from_shape_unknown_falls_back_to_v24() {
        // Anything we don't recognise gets the V2.4 sample rate so we never
        // silently resample down from 48 kHz to 32 kHz.
        assert_eq!(infer_sample_rate_from_shape(&[1, 192_000]), 48_000);
        assert_eq!(infer_sample_rate_from_shape(&[1, 1_000_000]), 48_000);
    }

    #[test]
    fn recommended_chunk_samples_v24_fixed() {
        assert_eq!(recommended_chunk_samples_from_shape(&[1, 144_000]), 144_000);
        assert_eq!(
            recommended_chunk_samples_from_shape(&[1, 1, 144_000]),
            144_000
        );
    }

    #[test]
    fn recommended_chunk_samples_v30_fixed() {
        // V3.0 fixed shape reports its own trained length (96 000 @ 32 kHz = 3 s).
        assert_eq!(recommended_chunk_samples_from_shape(&[1, 96_000]), 96_000);
        assert_eq!(
            recommended_chunk_samples_from_shape(&[1, 1, 96_000]),
            96_000
        );
    }

    #[test]
    fn recommended_chunk_samples_dynamic_picks_optimal() {
        // BirdNET+ V3.0.1 / BirdNET-Analyzer v3.0.0 default: 96 000 samples
        // = 3.0 s × 32 kHz.
        assert_eq!(recommended_chunk_samples_from_shape(&[1]), 96_000);
        assert_eq!(recommended_chunk_samples_from_shape(&[1, 1]), 96_000);
        assert_eq!(recommended_chunk_samples_from_shape(&[1, 1, 1]), 96_000);
    }

    #[test]
    fn recommended_chunk_secs_matches_3s_for_v24() {
        // V2.4: 144 000 / 48 000 = 3.0 s exactly.
        let samples = recommended_chunk_samples_from_shape(&[1, 144_000]);
        let rate = infer_sample_rate_from_shape(&[1, 144_000]);
        let secs = samples as f32 / rate as f32;
        assert!((secs - 3.0).abs() < 1e-6, "got {secs}, expected 3.0");
    }

    #[test]
    fn recommended_chunk_secs_matches_3s_for_v30_dynamic() {
        // V3.0.1 dynamic: 96 000 / 32 000 = 3.0 s exactly.
        let samples = recommended_chunk_samples_from_shape(&[1, 1]);
        let rate = infer_sample_rate_from_shape(&[1, 1]);
        let secs = samples as f32 / rate as f32;
        assert!((secs - 3.0).abs() < 1e-6, "got {secs}, expected 3.0");
    }

    #[test]
    fn recommended_chunk_secs_matches_3s_for_v30_fixed() {
        // V3.0 fixed: 96 000 / 32 000 = 3.0 s.
        let samples = recommended_chunk_samples_from_shape(&[1, 96_000]);
        let rate = infer_sample_rate_from_shape(&[1, 96_000]);
        let secs = samples as f32 / rate as f32;
        assert!((secs - 3.0).abs() < 1e-6, "got {secs}, expected 3.0");
    }

    #[test]
    fn expected_input_length_handles_known_shapes() {
        assert_eq!(expected_input_length(&[1, 144_000]), Some(144_000));
        assert_eq!(expected_input_length(&[1, 1, 144_000]), Some(144_000));
        assert_eq!(expected_input_length(&[1, 96_000]), Some(96_000));
        assert_eq!(expected_input_length(&[1]), Some(96_000));
        assert_eq!(expected_input_length(&[1, 1]), Some(96_000));
        assert_eq!(expected_input_length(&[1, 1, 1]), Some(96_000));
    }

    #[test]
    fn expected_input_length_rejects_unsupported_shapes() {
        // Anything outside rank 1/2/3 — or rank-2/3 with the sample axis
        // collapsed to 1 outside the recognised dynamic shapes — falls
        // through to None so the model loader can fail loudly instead of
        // silently producing a zero-length tensor.
        assert_eq!(expected_input_length(&[]), None);
        assert_eq!(expected_input_length(&[1, 1, 1, 1]), None);
    }

    #[test]
    fn expected_input_length_accepts_batch_dim_variations() {
        // The leading "batch" dim is ignored — the spec only cares about
        // the last dim being > 1. This is intentional so a model reporting
        // [B, samples] shape still works.
        assert_eq!(expected_input_length(&[2, 144_000]), Some(144_000));
        assert_eq!(expected_input_length(&[8, 1, 96_000]), Some(96_000));
    }

    #[test]
    fn dynamic_window_distinguishes_v301_from_legacy_v3_preview() {
        assert_eq!(
            dynamic_window_samples_for_labels(true),
            DYNAMIC_WINDOW_SAMPLES
        );
        assert_eq!(dynamic_window_samples_for_labels(true), 96_000);
        assert_eq!(
            dynamic_window_samples_for_labels(false),
            LEGACY_V3_DYNAMIC_WINDOW_SAMPLES
        );
        assert_eq!(dynamic_window_samples_for_labels(false), 144_000);

        // Fixed shapes ignore the dynamic window fallback; dynamic shapes use it.
        assert_eq!(
            recommended_chunk_samples_from_shape_with_dynamic_window(
                &[1, 96_000],
                LEGACY_V3_DYNAMIC_WINDOW_SAMPLES
            ),
            96_000
        );
        assert_eq!(
            recommended_chunk_samples_from_shape_with_dynamic_window(
                &[1, 1],
                LEGACY_V3_DYNAMIC_WINDOW_SAMPLES
            ),
            144_000
        );
        assert_eq!(
            recommended_chunk_samples_from_shape_with_dynamic_window(
                &[1, 1],
                DYNAMIC_WINDOW_SAMPLES
            ),
            96_000
        );
        assert_eq!(
            input_spec_from_shape_with_dynamic_window(&[1, 1], LEGACY_V3_DYNAMIC_WINDOW_SAMPLES)
                .window_samples,
            144_000
        );
        assert_eq!(
            input_spec_from_shape_with_dynamic_window(&[1, 1], DYNAMIC_WINDOW_SAMPLES)
                .window_samples,
            96_000
        );
        assert_eq!(
            input_spec_from_shape_with_dynamic_window(
                &[1, 128, 282],
                LEGACY_V3_DYNAMIC_WINDOW_SAMPLES
            )
            .window_samples,
            144_000
        );
        assert_eq!(
            expected_input_length_with_dynamic_window(&[1, 1], LEGACY_V3_DYNAMIC_WINDOW_SAMPLES),
            Some(144_000)
        );
        assert_eq!(
            expected_input_length_with_dynamic_window(&[1, 1], DYNAMIC_WINDOW_SAMPLES),
            Some(96_000)
        );
        assert_eq!(
            expected_input_length_with_dynamic_window(&[1, 144_000], DYNAMIC_WINDOW_SAMPLES),
            Some(144_000)
        );
        assert_eq!(
            expected_input_length_with_dynamic_window(&[], LEGACY_V3_DYNAMIC_WINDOW_SAMPLES),
            None
        );
    }

    /// Regression test for the v0.17.1 upgrade failure: legacy BirdNET+
    /// V3.0-preview3 models (dynamic `[1, 1]` shape, CSV labels without
    /// `birdnet_id`) must retain the 4.5 s (144 000-sample) window across both
    /// `load` and `load_from_bytes`, while BirdNET+ V3.0.1 (`birdnet_id`-keyed
    /// labels) uses 3.0 s (96 000 samples).
    #[test]
    fn loaded_dynamic_model_window_tracks_label_family_for_load_and_load_from_bytes() {
        let v301_csv = "ix,birdnet_id,scientific_name,common_name\n\
                        0,BN00001,Pica pica,Eurasian Magpie\n\
                        1,BN00002,Turdus merula,Eurasian Blackbird\n";
        let v301_labels = LabelSet::load_from_str(v301_csv).expect("v301 csv parses");
        assert!(v301_labels.has_birdnet_ids());

        let legacy_csv = "scientific_name,common_name,class,order\n\
                          Pica pica,Eurasian Magpie,Aves,Passeriformes\n\
                          Turdus merula,Eurasian Blackbird,Aves,Passeriformes\n";
        let legacy_labels = LabelSet::load_from_str(legacy_csv).expect("legacy csv parses");
        assert!(!legacy_labels.has_birdnet_ids());

        let dir = tempfile::tempdir().expect("tempdir");
        let model_path = dir.path().join("tiny_v30.onnx");
        std::fs::write(&model_path, TINY_V30_MODEL).expect("write model");

        for (mut model, expected_samples, expected_secs) in [
            (
                BirdNetModel::load_from_bytes(
                    TINY_V30_MODEL,
                    v301_labels.clone(),
                    ModelConfig::default(),
                )
                .expect("load_from_bytes v301"),
                96_000_usize,
                3.0_f32,
            ),
            (
                BirdNetModel::load_from_bytes(
                    TINY_V30_MODEL,
                    legacy_labels.clone(),
                    ModelConfig::default(),
                )
                .expect("load_from_bytes legacy"),
                144_000_usize,
                4.5_f32,
            ),
            (
                BirdNetModel::load(&model_path, v301_labels, ModelConfig::default())
                    .expect("load v301"),
                96_000_usize,
                3.0_f32,
            ),
            (
                BirdNetModel::load(&model_path, legacy_labels, ModelConfig::default())
                    .expect("load legacy"),
                144_000_usize,
                4.5_f32,
            ),
        ] {
            // Simulate a fully-dynamic `[batch, samples]` ONNX input (`[-1, -1]` -> `[1, 1]`).
            model.input_shape = vec![1, 1];
            assert_eq!(model.recommended_chunk_samples(), expected_samples);
            assert!((model.recommended_chunk_secs() - expected_secs).abs() < 1e-6);
            assert_eq!(model.input_spec().window_samples, expected_samples);
            assert!((model.input_spec().window_secs() - expected_secs).abs() < 1e-6);

            let full = vec![0.0_f32; expected_samples];
            let tensor = model
                .build_input_tensor(&full)
                .expect("build_input_tensor accepts expected length");
            let expected_i64 = i64::try_from(expected_samples).unwrap();
            assert_eq!(tensor.shape().as_ref(), &[1_i64, expected_i64]);

            // 70 000 samples: >= half of 96 000 (accepted for V3.0.1), < half
            // of 144 000 (rejected for legacy V3.0-preview3).
            let mid = vec![0.0_f32; 70_000];
            assert_eq!(
                model.build_input_tensor(&mid).is_ok(),
                expected_samples == 96_000
            );

            let windows = [
                BatchWindow {
                    audio: &full,
                    date: "2026-05-01",
                    time: "08:00:00",
                    start_secs: 0.0,
                    end_secs: expected_secs,
                    week: 18,
                },
                BatchWindow {
                    audio: &full,
                    date: "2026-05-01",
                    time: "08:00:00",
                    start_secs: expected_secs,
                    end_secs: expected_secs * 2.0,
                    week: 18,
                },
            ];
            let batch = model
                .build_batch_input_tensor(&windows)
                .expect("build_batch_input_tensor succeeds");
            let expected_i64 = i64::try_from(expected_samples).unwrap();
            assert_eq!(batch.shape().as_ref(), &[2_i64, expected_i64]);
        }
    }

    // ─── compute_confidence: the is_probability_output branch ───────────
    //
    // This is the function that lost half the Pica pica confidence signal
    // before the fix. Each test pins one cell in the decision matrix.

    #[test]
    fn compute_confidence_v30_probabilities_pass_through_at_default_sensitivity() {
        // At default sensitivity 1.0, calibrated V3.0 probabilities pass
        // through verbatim (exact bit-for-bit identity).
        for raw in [0.0_f32, 0.001, 0.25, 0.5, 0.9247, 1.0] {
            let out = compute_confidence(raw, 1.0, true);
            assert_eq!(out.to_bits(), raw.to_bits(), "identity at 1.0 for {raw}");
        }
    }

    #[test]
    fn compute_confidence_v30_sensitivity_matches_upstream_birdnet_logit_shift() {
        // Upstream `birdnet-team/birdnet` (`flat_logit_fast` +
        // `flat_sigmoid_logaddexp_fast`): higher sensitivity shifts logits UP
        // (more detections); lower sensitivity shifts logits DOWN (fewer).
        let p = 0.5_f32;
        let lower = compute_confidence(p, 0.75, true);
        let base = compute_confidence(p, 1.0, true);
        let higher = compute_confidence(p, 1.25, true);
        assert!(
            lower < base && base < higher,
            "monotonic in sensitivity: lower={lower}, base={base}, higher={higher}"
        );
        // logit(0.5) = 0; at sens=1.25 bias = +2.5 -> sigmoid(2.5) = 0.9241418
        assert!((higher - sigmoid(2.5)).abs() < 1e-6, "got {higher}");
        // at sens=0.75 bias = -2.5 -> sigmoid(-2.5) = 0.0758582
        assert!((lower - sigmoid(-2.5)).abs() < 1e-6, "got {lower}");

        // Saturated endpoints 0.0 and 1.0 must stay finite (clipped at +-15).
        let zero_hi = compute_confidence(0.0, 1.25, true);
        let one_lo = compute_confidence(1.0, 0.75, true);
        assert!(zero_hi.is_finite() && zero_hi < 1e-5, "got {zero_hi}");
        assert!(one_lo.is_finite() && one_lo > 0.99999, "got {one_lo}");
    }

    #[test]
    fn non_finite_sensitivity_never_produces_nan_confidence() {
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert_eq!(logit_slope(bad).to_bits(), 1.0_f32.to_bits());
            let logit_conf = compute_confidence(1.5, bad, false);
            assert!(
                logit_conf.is_finite() && (0.0..=1.0).contains(&logit_conf),
                "logit confidence for {bad} must stay finite in [0, 1], got {logit_conf}"
            );
            let prob_conf = compute_confidence(0.73, bad, true);
            assert_eq!(
                prob_conf.to_bits(),
                0.73_f32.to_bits(),
                "probability confidence for {bad} must pass through unchanged"
            );
        }
    }

    #[test]
    fn predict_chunks_batch_honours_max_batch_size_one() {
        let mut model = BirdNetModel::load_from_bytes(
            TINY_V30_MODEL,
            LabelSet::from_entries(vec![
                ("Pica pica".into(), "Eurasian Magpie".into()),
                ("Turdus merula".into(), "Eurasian Blackbird".into()),
                ("Parus major".into(), "Great Tit".into()),
                ("Homo sapiens".into(), "Human".into()),
            ]),
            ModelConfig {
                confidence_threshold: 0.0,
                max_batch_size: 1,
                ..ModelConfig::default()
            },
        )
        .expect("load tiny v30");
        // Even if dynamic batching is reported by the session, max_batch_size=1
        // must execute the single-chunk path without forcing batch_size=2 (the
        // tiny fixture has a fixed batch=1 shape, so trying batch_size=2 fails
        // with an ONNX Runtime shape error — proving the single-chunk fallback
        // actually ran).
        model.has_dynamic_batch = true;
        let len = model.recommended_chunk_samples();
        let a = vec![0.1_f32; len];
        let b = vec![0.2_f32; len];
        let single_a = model
            .predict_chunk(&a, "2026-05-01", "08:00:00", 0.0, 3.0, 18)
            .expect("single a");
        let single_b = model
            .predict_chunk(&b, "2026-05-01", "08:00:00", 3.0, 6.0, 18)
            .expect("single b");
        let batched = model
            .predict_chunks_batch(&[
                BatchWindow {
                    audio: &a,
                    date: "2026-05-01",
                    time: "08:00:00",
                    start_secs: 0.0,
                    end_secs: 3.0,
                    week: 18,
                },
                BatchWindow {
                    audio: &b,
                    date: "2026-05-01",
                    time: "08:00:00",
                    start_secs: 3.0,
                    end_secs: 6.0,
                    week: 18,
                },
            ])
            .expect("batch with max_batch_size=1 falls back to single-chunk");
        assert_eq!(batched.len(), 2);
        assert_eq!(batched[0].detections.len(), single_a.detections.len());
        assert_eq!(batched[1].detections.len(), single_b.detections.len());
        assert_eq!(batched[0].non_finite_scores, 0);
        assert_eq!(batched[1].non_finite_scores, 0);

        // `max_batch_size == 0` must also take the single-chunk fallback rather
        // than clamping up to batch_size=2 on a fixed-batch fixture.
        model.config.max_batch_size = 0;
        let zero_batched = model
            .predict_chunks_batch(&[
                BatchWindow {
                    audio: &a,
                    date: "2026-05-01",
                    time: "08:00:00",
                    start_secs: 0.0,
                    end_secs: 3.0,
                    week: 18,
                },
                BatchWindow {
                    audio: &b,
                    date: "2026-05-01",
                    time: "08:00:00",
                    start_secs: 3.0,
                    end_secs: 6.0,
                    week: 18,
                },
            ])
            .expect("batch with max_batch_size=0 falls back to single-chunk");
        assert_eq!(zero_batched.len(), 2);
    }

    #[test]
    fn compute_confidence_applies_shift_at_exact_epsilon_from_one() {
        // Guard is `(sensitivity - 1.0).abs() < f32::EPSILON` (strict `<`), so
        // `1.0 ± EPSILON` must enter the logit-shift branch rather than
        // returning `p` unchanged.
        let shifted_up = compute_confidence(0.5, 1.0 + f32::EPSILON, true);
        let shifted_down = compute_confidence(0.5, 1.0 - f32::EPSILON, true);
        assert!(
            shifted_up > 0.5,
            "sensitivity = 1.0 + EPSILON must shift probability upward, got {shifted_up}"
        );
        assert!(
            shifted_down < 0.5,
            "sensitivity = 1.0 - EPSILON must shift probability downward, got {shifted_down}"
        );
    }

    #[test]
    fn is_dynamic_dim_and_session_dynamic_batch_detection() {
        assert!(is_dynamic_dim(-1));
        assert!(!is_dynamic_dim(0));
        assert!(!is_dynamic_dim(1));

        assert!(!load_tiny_v24().has_dynamic_batch());
        assert!(!load_tiny_v30().has_dynamic_batch());

        let dyn_model = BirdNetModel::load_from_bytes(
            TINY_DYNAMIC_MODEL,
            tiny_labels(),
            ModelConfig {
                output_scale: Some(OutputScale::Probability),
                ..ModelConfig::default()
            },
        )
        .expect("dynamic model loads");
        assert!(dyn_model.has_dynamic_batch());
    }

    #[test]
    fn sensitivity_normalisation_respects_explicit_flag_and_scale_for_file_and_bytes() {
        // Probability model with non-explicit sensitivity normalises to 1.0.
        let prob_default = BirdNetModel::load_from_bytes(
            TINY_V30_MODEL,
            tiny_labels(),
            ModelConfig {
                sensitivity: 1.25,
                sensitivity_explicit: false,
                ..ModelConfig::default()
            },
        )
        .expect("v30 bytes load");
        assert!(
            (prob_default.config().sensitivity - crate::config::DEFAULT_V3_SENSITIVITY).abs()
                < f32::EPSILON,
            "unset sensitivity on probability model must normalise to 1.0, got {}",
            prob_default.config().sensitivity
        );

        // Same normalisation via `BirdNetModel::load` from a real file on disk.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("tiny_v30.onnx");
        std::fs::write(&path, TINY_V30_MODEL).expect("write fixture");
        let prob_file = BirdNetModel::load(
            &path,
            tiny_labels(),
            ModelConfig {
                sensitivity: 1.25,
                sensitivity_explicit: false,
                ..ModelConfig::default()
            },
        )
        .expect("v30 file load");
        assert!(
            (prob_file.config().sensitivity - crate::config::DEFAULT_V3_SENSITIVITY).abs()
                < f32::EPSILON
        );

        // Probability model with explicit sensitivity preserves the operator value.
        let prob_explicit = BirdNetModel::load_from_bytes(
            TINY_V30_MODEL,
            tiny_labels(),
            ModelConfig {
                sensitivity: 1.25,
                sensitivity_explicit: true,
                ..ModelConfig::default()
            },
        )
        .expect("v30 explicit load");
        assert!(
            (prob_explicit.config().sensitivity - 1.25).abs() < f32::EPSILON,
            "explicit sensitivity on probability model must be preserved"
        );

        // Logit model with non-explicit sensitivity preserves BirdNET-Pi's 1.25.
        let logit_default = BirdNetModel::load_from_bytes(
            TINY_V24_MODEL,
            tiny_labels(),
            ModelConfig {
                sensitivity: 1.25,
                sensitivity_explicit: false,
                ..ModelConfig::default()
            },
        )
        .expect("v24 load");
        assert!(
            (logit_default.config().sensitivity - 1.25).abs() < f32::EPSILON,
            "non-explicit sensitivity on logit model must not be overwritten"
        );
    }

    #[test]
    fn species_bars_and_model_accessors_report_exact_values() {
        let mut overrides = HashMap::new();
        overrides.insert("Species_1".to_owned(), f64::from(0.42_f32));
        let bars = SpeciesBars::new(0.75, overrides);

        assert!((bars.bar_for("Species_1") - f64::from(0.42_f32)).abs() < 1e-12);
        assert!((bars.bar_for("Unknown") - 0.75).abs() < 1e-12);
        assert!(bars.admits("Species_1", 0.42_f32));
        assert!(!bars.admits("Species_1", 0.41_f32));
        assert!(!bars.admits("Species_1", f32::NAN));
        assert!(bars.admits("Unknown", 0.75_f32));
        assert!(!bars.admits("Unknown", 0.74_f32));

        let v24 = load_tiny_v24();
        assert_eq!(v24.label_count(), 11);
        assert_eq!(v24.embedding_output_idx(), None);
        assert_eq!(v24.last_non_finite_scores(), 0);

        let mut v30 = BirdNetModel::load_from_bytes(
            TINY_V30_MODEL,
            tiny_labels(),
            ModelConfig {
                confidence_threshold: 0.20,
                ..ModelConfig::default()
            },
        )
        .expect("v30 loads");
        assert_eq!(v30.label_count(), 11);
        assert_eq!(v30.embedding_output_idx(), Some(0));
        assert_eq!(v30.last_non_finite_scores(), 0);

        // Clean window keeps last_non_finite_scores at 0; two non-finite scores report 2.
        let before = run_window(&mut v30, &[0.60, 0.50]);
        assert_eq!(v30.last_non_finite_scores(), 0);
        assert_eq!(before.detections.len(), 2);

        // `set_storable_bars` filters out Species_0 (0.60 < default 0.70) while
        // keeping Species_1 (0.50 >= override 0.40).
        let mut per_species = HashMap::new();
        per_species.insert("Species_1".to_owned(), 0.40);
        v30.set_storable_bars(Some(SpeciesBars::new(0.70, per_species)));
        let filtered = run_window(&mut v30, &[0.60, 0.50]);
        assert_eq!(filtered.detections.len(), 1);
        assert_eq!(filtered.detections[0].scientific_name, "Species_1");

        v30.set_storable_bars(None);
        let restored = run_window(&mut v30, &[f32::NAN, f32::INFINITY, 0.50]);
        assert_eq!(v30.last_non_finite_scores(), 2);
        assert_eq!(restored.detections.len(), 1);
        assert_eq!(restored.detections[0].scientific_name, "Species_2");
    }

    #[test]
    fn predict_chunk_captures_embedding_only_when_enabled_and_detected() {
        let mut capturing = BirdNetModel::load_from_bytes(
            TINY_V30_MODEL,
            tiny_labels(),
            ModelConfig {
                confidence_threshold: 0.50,
                capture_embeddings: true,
                ..ModelConfig::default()
            },
        )
        .expect("v30 capturing loads");

        let quiet = run_window(&mut capturing, &[0.10; 11]);
        assert!(quiet.detections.is_empty());
        assert!(
            quiet.embedding.is_none(),
            "quiet windows must not allocate or capture an embedding"
        );

        let active = run_window(&mut capturing, &[0.90]);
        assert_eq!(active.detections.len(), 1);
        assert_eq!(
            active.embedding.as_ref().map(Vec::len),
            Some(1280),
            "detecting window must capture the 1280-dim embedding"
        );

        let mut disabled = BirdNetModel::load_from_bytes(
            TINY_V30_MODEL,
            tiny_labels(),
            ModelConfig {
                confidence_threshold: 0.50,
                capture_embeddings: false,
                ..ModelConfig::default()
            },
        )
        .expect("v30 non-capturing loads");
        let no_emb = run_window(&mut disabled, &[0.90]);
        assert_eq!(no_emb.detections.len(), 1);
        assert!(no_emb.embedding.is_none());
    }

    #[test]
    fn batch_stride_validates_divisibility_and_non_empty() {
        assert_eq!(batch_stride(33, 3, "class").expect("33 / 3 = 11"), 11);
        assert!(batch_stride(23, 2, "class").is_err());
        assert!(batch_stride(0, 2, "class").is_err());
        assert!(batch_stride(10, 0, "class").is_err());
        assert!(batch_stride(0, 0, "class").is_err());
    }

    /// Encode a minimal valid ONNX `ModelProto` (opset 13, IR 8) with dynamic
    /// batch axis `input: [batch, 11]` and two outputs:
    /// * output 0 `embeddings: [batch, 22]` via `Concat(axis=1, [input, input])`
    /// * output 1 `predictions: [batch, 11]` via `Identity(input)`
    fn build_dynamic_two_output_onnx() -> Vec<u8> {
        fn push_varint(buf: &mut Vec<u8>, mut v: u64) {
            loop {
                let byte = (v & 0x7f) as u8;
                v >>= 7;
                if v == 0 {
                    buf.push(byte);
                    break;
                }
                buf.push(byte | 0x80);
            }
        }
        fn push_field_varint(buf: &mut Vec<u8>, field: u32, v: u64) {
            push_varint(buf, u64::from(field << 3));
            push_varint(buf, v);
        }
        fn push_field_bytes(buf: &mut Vec<u8>, field: u32, data: &[u8]) {
            push_varint(buf, u64::from((field << 3) | 2));
            push_varint(buf, data.len() as u64);
            buf.extend_from_slice(data);
        }
        fn make_value_info(name: &str, cols: u64) -> Vec<u8> {
            let mut dim_batch = Vec::new();
            push_field_bytes(&mut dim_batch, 2, b"batch");
            let mut dim_cols = Vec::new();
            push_field_varint(&mut dim_cols, 1, cols);
            let mut shape = Vec::new();
            push_field_bytes(&mut shape, 1, &dim_batch);
            push_field_bytes(&mut shape, 1, &dim_cols);
            let mut tensor_type = Vec::new();
            push_field_varint(&mut tensor_type, 1, 1); // FLOAT
            push_field_bytes(&mut tensor_type, 2, &shape);
            let mut type_proto = Vec::new();
            push_field_bytes(&mut type_proto, 1, &tensor_type);
            let mut vi = Vec::new();
            push_field_bytes(&mut vi, 1, name.as_bytes());
            push_field_bytes(&mut vi, 2, &type_proto);
            vi
        }

        // Node 0: Concat(axis=1, ["input", "input"]) -> ["embeddings"]
        let mut attr_axis = Vec::new();
        push_field_bytes(&mut attr_axis, 1, b"axis");
        push_field_varint(&mut attr_axis, 3, 1); // i = 1
        push_field_varint(&mut attr_axis, 20, 2); // type = INT
        let mut concat_node = Vec::new();
        push_field_bytes(&mut concat_node, 1, b"input");
        push_field_bytes(&mut concat_node, 1, b"input");
        push_field_bytes(&mut concat_node, 2, b"embeddings");
        push_field_bytes(&mut concat_node, 4, b"Concat");
        push_field_bytes(&mut concat_node, 5, &attr_axis);

        // Node 1: Identity(["input"]) -> ["predictions"]
        let mut id_node = Vec::new();
        push_field_bytes(&mut id_node, 1, b"input");
        push_field_bytes(&mut id_node, 2, b"predictions");
        push_field_bytes(&mut id_node, 4, b"Identity");

        let mut graph = Vec::new();
        push_field_bytes(&mut graph, 1, &concat_node);
        push_field_bytes(&mut graph, 1, &id_node);
        push_field_bytes(&mut graph, 2, b"tiny_dynamic_two_output");
        push_field_bytes(&mut graph, 11, &make_value_info("input", 11));
        push_field_bytes(&mut graph, 12, &make_value_info("embeddings", 22));
        push_field_bytes(&mut graph, 12, &make_value_info("predictions", 11));

        let mut opset = Vec::new();
        push_field_varint(&mut opset, 2, 13);

        let mut model = Vec::new();
        push_field_varint(&mut model, 1, 8); // ir_version = 8
        push_field_bytes(&mut model, 2, b"birdnet-test");
        push_field_bytes(&mut model, 7, &graph);
        push_field_bytes(&mut model, 8, &opset);
        model
    }

    #[test]
    fn predict_chunks_batch_executes_dynamic_batches_and_embeddings() {
        let onnx_bytes = build_dynamic_two_output_onnx();
        let mut model = BirdNetModel::load_from_bytes(
            &onnx_bytes,
            tiny_labels(),
            ModelConfig {
                output_scale: Some(OutputScale::Probability),
                confidence_threshold: 0.50,
                capture_embeddings: true,
                max_batch_size: 2,
                ..ModelConfig::default()
            },
        )
        .expect("dynamic two-output fixture loads");
        assert!(model.has_dynamic_batch());
        assert_eq!(model.embedding_output_idx(), Some(0));
        assert_eq!(model.embedding_width(), Some(22));

        // Empty input returns empty output without touching the session.
        assert!(model.predict_chunks_batch(&[]).expect("empty").is_empty());

        let mut w0 = [0.05_f32; 11];
        w0[0] = 0.90;
        let mut w1 = [0.05_f32; 11];
        w1[1] = 0.85;
        let mut w2 = [0.05_f32; 11];
        w2[2] = 0.80;
        let w3 = [0.10_f32; 11]; // quiet
        let w4 = [0.02_f32; 11]; // quiet tail group of size 1

        let windows = [
            BatchWindow {
                audio: &w0,
                date: "2026-05-01",
                time: "08:00:00",
                start_secs: 0.0,
                end_secs: 3.0,
                week: 18,
            },
            BatchWindow {
                audio: &w1,
                date: "2026-05-01",
                time: "08:00:00",
                start_secs: 3.0,
                end_secs: 6.0,
                week: 18,
            },
            BatchWindow {
                audio: &w2,
                date: "2026-05-01",
                time: "08:00:00",
                start_secs: 6.0,
                end_secs: 9.0,
                week: 18,
            },
            BatchWindow {
                audio: &w3,
                date: "2026-05-01",
                time: "08:00:00",
                start_secs: 9.0,
                end_secs: 12.0,
                week: 18,
            },
            BatchWindow {
                audio: &w4,
                date: "2026-05-01",
                time: "08:00:00",
                start_secs: 12.0,
                end_secs: 15.0,
                week: 18,
            },
        ];

        let preds = model
            .predict_chunks_batch(&windows)
            .expect("batched inference succeeds");
        assert_eq!(preds.len(), 5);

        // Group 1 (both detecting): each gets its own concatenated embedding.
        assert_eq!(preds[0].detections[0].scientific_name, "Species_0");
        assert_eq!(preds[1].detections[0].scientific_name, "Species_1");
        let mut expected_e0 = w0.to_vec();
        expected_e0.extend_from_slice(&w0);
        let mut expected_e1 = w1.to_vec();
        expected_e1.extend_from_slice(&w1);
        assert_eq!(preds[0].embedding.as_deref(), Some(expected_e0.as_slice()));
        assert_eq!(preds[1].embedding.as_deref(), Some(expected_e1.as_slice()));

        // Group 2 (mixed): only the detecting window receives an embedding.
        assert_eq!(preds[2].detections[0].scientific_name, "Species_2");
        let mut expected_e2 = w2.to_vec();
        expected_e2.extend_from_slice(&w2);
        assert_eq!(preds[2].embedding.as_deref(), Some(expected_e2.as_slice()));
        assert!(preds[3].detections.is_empty());
        assert!(preds[3].embedding.is_none());

        // Group 3 (tail batch of 1, quiet): no detection and no embedding.
        assert!(preds[4].detections.is_empty());
        assert!(preds[4].embedding.is_none());

        // A slice shorter than half the expected window length is rejected.
        let short = [0.0_f32; 4];
        assert!(
            model
                .predict_chunks_batch(&[
                    BatchWindow {
                        audio: &w0,
                        date: "2026-05-01",
                        time: "08:00:00",
                        start_secs: 0.0,
                        end_secs: 3.0,
                        week: 18,
                    },
                    BatchWindow {
                        audio: &short,
                        date: "2026-05-01",
                        time: "08:00:00",
                        start_secs: 3.0,
                        end_secs: 6.0,
                        week: 18,
                    },
                ])
                .is_err()
        );

        // Rank-3 dynamic-batch fixture `[batch, 1, 11]` exercises the `[_, 1, _]`
        // tensor-shape branch of `build_batch_input_tensor`.
        let mut rank3 = BirdNetModel::load_from_bytes(
            TINY_DYNAMIC_MODEL,
            tiny_labels(),
            ModelConfig {
                output_scale: Some(OutputScale::Probability),
                confidence_threshold: 0.50,
                max_batch_size: 2,
                ..ModelConfig::default()
            },
        )
        .expect("rank-3 dynamic loads");
        let r3_preds = rank3
            .predict_chunks_batch(&windows[..2])
            .expect("rank-3 batched inference succeeds");
        assert_eq!(r3_preds.len(), 2);
        assert_eq!(r3_preds[0].detections[0].scientific_name, "Species_0");
        assert_eq!(r3_preds[1].detections[0].scientific_name, "Species_1");

        // Fixed-batch model with `max_batch_size = 4` must fall back to
        // single-chunk inference instead of passing `[2, 96_000]` to a `[1, 96_000]`
        // session.
        let mut fixed = BirdNetModel::load_from_bytes(
            TINY_V30_MODEL,
            tiny_labels(),
            ModelConfig {
                confidence_threshold: 0.50,
                max_batch_size: 4,
                ..ModelConfig::default()
            },
        )
        .expect("fixed v30 loads");
        assert!(!fixed.has_dynamic_batch());
        let fw0 = window_with(&[0.90]);
        let fw1 = window_with(&[0.0, 0.85]);
        let fixed_preds = fixed
            .predict_chunks_batch(&[
                BatchWindow {
                    audio: &fw0,
                    date: "2026-05-01",
                    time: "08:00:00",
                    start_secs: 0.0,
                    end_secs: 3.0,
                    week: 18,
                },
                BatchWindow {
                    audio: &fw1,
                    date: "2026-05-01",
                    time: "08:00:00",
                    start_secs: 3.0,
                    end_secs: 6.0,
                    week: 18,
                },
            ])
            .expect("fixed-batch model falls back to single-chunk");
        assert_eq!(fixed_preds[0].detections[0].scientific_name, "Species_0");
        assert_eq!(fixed_preds[1].detections[0].scientific_name, "Species_1");
    }

    #[test]
    fn compute_confidence_v30_clamps_out_of_range() {
        // Numerically noisy probabilities can spike outside [0, 1]; we clamp
        // rather than panic. Non-finite values are not clamped — see
        // `compute_confidence_non_finite_is_never_a_detection`.
        assert!((compute_confidence(-0.05, 1.0, true) - 0.0).abs() < 1e-6);
        assert!((compute_confidence(1.05, 1.0, true) - 1.0).abs() < 1e-6);
    }

    /// A model that overflows emits `inf`. `clamp(+inf)` is 1.0 and
    /// `sigmoid(+inf)` is 1.0, so before this an overflowing output was a
    /// detection at 100 % — of whichever label sat at that index — on both
    /// output paths. NaN was dropped only because `NaN >= t` is false.
    #[test]
    fn compute_confidence_non_finite_is_never_a_detection() {
        for raw in [f32::INFINITY, f32::NEG_INFINITY, f32::NAN] {
            for is_probability in [true, false] {
                let c = compute_confidence(raw, 1.0, is_probability);
                assert!(
                    c.to_bits() == 0.0_f32.to_bits(),
                    "raw {raw} (probability={is_probability}) gave {c}, not 0.0"
                );
            }
        }
    }

    /// The counterpart: finite extremes still saturate as before, so the
    /// guard is on finiteness and not a cap on high scores.
    #[test]
    fn compute_confidence_finite_extremes_still_saturate() {
        assert!((compute_confidence(f32::MAX, 1.0, true) - 1.0).abs() < 1e-6);
        assert!((compute_confidence(40.0, 1.0, false) - 1.0).abs() < 1e-6);
    }

    /// The privacy gate fails the other way: a human score the model could
    /// not produce is treated as speech present, so the clip is masked.
    /// The rank is how many classes outscored the best human class, so the
    /// top answer is `0` and BirdNET-Pi's "within the first ten" is `< 10`.
    #[test]
    fn human_rank_counts_the_classes_that_outscored_the_best_human_class() {
        // Classes 0..=4; classes 1 and 3 are human. Scores: the best human
        // class (index 3, 2.0) is outscored by class 0 (5.0) and class 2 (3.0).
        let scores = [5.0, 1.0, 3.0, 2.0, -1.0];
        assert_eq!(human_rank(&scores, &[1, 3]), Some(2));
        // The top answer is rank 0, whichever human class holds it.
        assert_eq!(human_rank(&[0.1, 9.0, 0.3], &[1]), Some(0));
        // Ties do not push a class below its equal.
        assert_eq!(human_rank(&[2.0, 2.0, 1.0], &[1]), Some(0));
        // No human class, or none inside the output: nothing to rank.
        assert_eq!(human_rank(&scores, &[]), None);
        assert_eq!(human_rank(&scores, &[99]), None);
    }

    #[test]
    fn probability_model_zero_human_score_does_not_rank_via_fp16_ties() {
        // On FP16 BirdNET+ V3.0.1, thousands of silent classes flush to 0.0.
        // Only two birds scored > 0.0; Homo sapiens tied at 0.0 must NOT rank 2 (< 10).
        let scores = [0.85, 0.42, 0.0, 0.0, 0.0, 0.0];
        assert_eq!(
            human_rank_for_scale(&scores, &[2], OutputScale::Probability),
            None
        );
        // Non-zero human probability still ranks normally.
        let active = [0.85, 0.42, 0.30, 0.0, 0.0, 0.0];
        assert_eq!(
            human_rank_for_scale(&active, &[2], OutputScale::Probability),
            Some(2)
        );
        // Logit-scale 0.0 (sigmoid = 0.50) still ranks normally.
        assert_eq!(
            human_rank_for_scale(&scores, &[2], OutputScale::Logit),
            Some(2)
        );
        // Non-finite probability still fails closed toward privacy (rank 0).
        assert_eq!(
            human_rank_for_scale(&[0.5, f32::NAN, 0.0], &[1], OutputScale::Probability),
            Some(0)
        );
    }

    /// A damaged output must not be able to switch the privacy filter off: a
    /// human class that is not finite ranks first, as `Scoring::human_confidence`
    /// reads it as certain speech.
    #[test]
    fn a_non_finite_human_score_ranks_first() {
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert_eq!(human_rank(&[5.0, bad, 3.0], &[1]), Some(0), "{bad}");
        }
    }

    #[test]
    fn human_confidence_non_finite_is_speech_present() {
        let outputs = [0.0_f32, 1.0, 2.0];
        for scale in [
            OutputScale::Logit,
            OutputScale::Probability,
            OutputScale::Softmax,
        ] {
            let scoring = Scoring::new(scale, 1.0, &outputs);
            for raw in [f32::INFINITY, f32::NEG_INFINITY, f32::NAN] {
                assert!(
                    (scoring.human_confidence(raw) - 1.0).abs() < 1e-6,
                    "{scale:?}: raw {raw}"
                );
            }
        }
        let logit = Scoring::new(OutputScale::Logit, 1.0, &outputs);
        assert!((logit.human_confidence(0.0) - 0.5).abs() < 1e-6);
    }

    /// The softmax's own arithmetic, against values worked out by hand: logits
    /// `[ln 1, ln 2, ln 3, ln 4]` are shares `[0.1, 0.2, 0.3, 0.4]` of 10.
    #[test]
    fn a_softmax_confidence_is_the_share_of_the_window_the_class_holds() {
        let logits = [1.0_f32.ln(), 2.0_f32.ln(), 3.0_f32.ln(), 4.0_f32.ln()];
        let scoring = Scoring::new(OutputScale::Softmax, 1.0, &logits);
        let got: Vec<f32> = logits.iter().map(|&z| scoring.confidence(z)).collect();
        for (g, want) in got.iter().zip([0.1, 0.2, 0.3, 0.4]) {
            assert!((g - want).abs() < 1e-6, "{got:?}");
        }
        assert!(
            (got.iter().sum::<f32>() - 1.0).abs() < 1e-6,
            "they sum to 1"
        );
    }

    /// A softmax logit is meaningful only against the others, so adding one
    /// constant to every logit changes nothing, and sensitivity (a sigmoid
    /// setting) does not move it. A sigmoid does move under both.
    #[test]
    fn a_softmax_ignores_a_shift_of_every_logit_and_the_sensitivity() {
        let base = [2.0_f32, 5.0, -1.0, 0.5];
        let shifted: Vec<f32> = base.iter().map(|z| z + 7.0).collect();
        let a = Scoring::new(OutputScale::Softmax, 1.25, &base);
        let b = Scoring::new(OutputScale::Softmax, 0.5, &shifted);
        for (x, y) in base.iter().zip(&shifted) {
            assert!((a.confidence(*x) - b.confidence(*y)).abs() < 1e-6);
        }
        let s1 = Scoring::new(OutputScale::Logit, 1.25, &base).confidence(5.0);
        let s2 = Scoring::new(OutputScale::Logit, 1.25, &shifted).confidence(12.0);
        assert!((s1 - s2).abs() > 0.01, "a sigmoid is not shift-invariant");
    }

    /// The reason for the whole change, measured on Perch v2 with a real
    /// recording: a thousand classes cleared 0.70 through a sigmoid in every
    /// window. A softmax can never put more than one class over 0.5.
    #[test]
    fn at_most_one_class_can_clear_one_half_under_a_softmax() {
        // Fourteen thousand classes, all of them plausible-looking logits.
        let logits: Vec<f32> = (0..14_795_u32)
            .map(|i| 3.0 + f32::from(u8::try_from(i % 7).unwrap()))
            .collect();
        let sigmoid_over: usize = logits
            .iter()
            .filter(|&&z| compute_confidence(z, 1.25, false) >= 0.7)
            .count();
        assert!(
            sigmoid_over > 10_000,
            "the sigmoid reads nearly all of them as present"
        );
        let scoring = Scoring::new(OutputScale::Softmax, 1.25, &logits);
        let over_half = logits
            .iter()
            .filter(|&&z| scoring.confidence(z) >= 0.5)
            .count();
        assert_eq!(
            over_half, 0,
            "no class dominates a window of near-equal logits"
        );
    }

    /// Large logits must not overflow `exp`, and a class that is not a number
    /// scores 0 without poisoning the others.
    #[test]
    fn a_softmax_survives_huge_and_non_finite_outputs() {
        let logits = [
            1.0e30_f32,
            1.0e30,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
        ];
        let scoring = Scoring::new(OutputScale::Softmax, 1.0, &logits);
        assert!(
            (scoring.confidence(1.0e30) - 0.5).abs() < 1e-6,
            "two equal finite classes share it"
        );
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert!(scoring.confidence(bad).abs() < f32::EPSILON, "{bad}");
        }
        let none = Scoring::new(OutputScale::Softmax, 1.0, &[f32::NAN, f32::INFINITY]);
        assert!(
            none.confidence(3.0).abs() < f32::EPSILON,
            "no finite output, no probability"
        );
    }

    #[test]
    fn compute_confidence_v24_logits_get_sigmoid() {
        // V2.4 raw logit 0 should map to 0.5.
        let conf = compute_confidence(0.0, 1.0, false);
        assert!((conf - 0.5).abs() < 1e-6);
    }

    #[test]
    fn compute_confidence_v24_sensitivity_is_birdnet_pis_inverted_slope() {
        // A higher SENSITIVITY is a LOWER slope (BirdNET-Pi: clamp(2 - S, 0.5, 1.5)),
        // which pulls a positive logit toward 0.5 ...
        let strict = compute_confidence(2.0, 1.5, false);
        let default = compute_confidence(2.0, 1.0, false);
        let lax = compute_confidence(2.0, 0.5, false);
        assert!(
            strict < default && default < lax,
            "{strict} {default} {lax}"
        );
        // ... and a negative one toward 0.5 from below, i.e. upward.
        assert!(compute_confidence(-2.0, 1.5, false) > compute_confidence(-2.0, 0.5, false));
        // The slope itself, including the clamp at both ends.
        assert!((logit_slope(1.25) - 0.75).abs() < 1e-6);
        assert!((logit_slope(1.0) - 1.0).abs() < 1e-6);
        assert!((logit_slope(0.0) - 1.5).abs() < 1e-6, "clamped to 1.5");
        assert!((logit_slope(9.0) - 0.5).abs() < 1e-6, "clamped to 0.5");
    }

    /// The numbers BirdNET-Pi itself asserts for this recording
    /// (`scripts/utils/analysis.py`, `__main__`: 0.912, 0.9316, 0.8857 for the
    /// three Pica pica windows of its test file, model V2.4 FP16, defaults
    /// SENSITIVITY=1.25), reproduced from the raw V2.4 logits our pipeline
    /// reads from `tests/testdata/Pica_pica_30s.wav` (windows at 3, 12 and 21 s).
    /// With the old `sigmoid(1.25 * raw)` these came out 0.980 / 0.987 / 0.968.
    #[test]
    fn v24_confidence_reproduces_birdnet_pis_expected_values() {
        for (raw, expected) in [(3.123_f32, 0.912_f32), (3.486, 0.9316), (2.739, 0.8857)] {
            let got = compute_confidence(raw, 1.25, false);
            assert!(
                (got - expected).abs() < 1.5e-3,
                "raw {raw}: got {got}, BirdNET-Pi expects {expected}"
            );
        }
    }

    /// Regression for the V3.0 sigmoid-on-probabilities bug.
    ///
    /// On the bundled WAV, the model rated the Magpie at 0.9247. The old
    /// pipeline ran sigmoid(1.0 * 0.9247) = 0.7158 and silently lost the
    /// confidence signal. After the fix the probability passes through
    /// untouched.
    #[test]
    fn regression_v30_probability_not_sigmoided() {
        let model_output = 0.9247_f32;
        let new_path = compute_confidence(model_output, 1.0, true);
        // Within rounding of the model output itself.
        assert!(
            (new_path - 0.9247).abs() < 1e-4,
            "V3.0 probability path lost the signal: got {new_path}"
        );
        // What the old (buggy) path would have produced — kept here so a
        // re-introduction of the bug shows up as an explicit mismatch in
        // the assertion message.
        let old_buggy_path = sigmoid(1.0 * model_output);
        assert!(
            (old_buggy_path - 0.7158).abs() < 5e-4,
            "sigmoid(0.9247) was {old_buggy_path}, expected ~0.7158"
        );
        assert!(
            new_path > old_buggy_path + 0.2,
            "the fix must lift confidence by > 0.2 on this anchor"
        );
    }

    // ─── the human score (S-5) ──────────────────────────────────────────

    /// Eleven labels, with a human class at output index 3.
    fn labels_with_a_human_at_3() -> LabelSet {
        LabelSet::from_entries(
            (0..11)
                .map(|i| {
                    if i == 3 {
                        ("Homo sapiens".to_string(), "Human".to_string())
                    } else {
                        (format!("Species_{i}"), format!("Bird {i}"))
                    }
                })
                .collect(),
        )
    }

    /// The tiny V3.0 model's `predictions` output is a slice of its input, so
    /// output `i` is `audio[i]`: this puts every other class at 0.5 and the
    /// human class at `human`.
    fn audio_with_human_at(human: f32) -> Vec<f32> {
        let mut audio = vec![0.5_f32; 96_000];
        audio[3] = human;
        audio
    }

    /// The human score is read before the detection threshold and the top-N
    /// cut, so the privacy filter's threshold can bind on it.
    ///
    /// Speech at 0.02 never becomes a detection at a threshold of 0.1, and
    /// under the inherited design that was the end of it: the privacy filter
    /// scanned the detection list, found no human, and its own threshold never
    /// mattered. Here the score is 0.02 whatever the detection threshold is.
    #[test]
    fn the_human_score_does_not_depend_on_the_detection_threshold_or_top_n() {
        let audio = audio_with_human_at(0.02);
        let chunk = |threshold: f32, top_n: usize| {
            let mut m = BirdNetModel::load_from_bytes(
                TINY_V30_MODEL,
                labels_with_a_human_at_3(),
                ModelConfig {
                    confidence_threshold: threshold,
                    top_n,
                    ..ModelConfig::default()
                },
            )
            .expect("tiny V3.0 model loads");
            m.predict_chunk(&audio, "2026-05-19", "09:00:00", 0.0, 3.0, 20)
                .expect("predict")
        };

        let lenient = chunk(0.1, 10);
        assert!(
            lenient
                .detections
                .iter()
                .all(|d| !names_a_human(&d.scientific_name, &d.common_name)),
            "speech at 0.02 must not be a detection at a threshold of 0.1: {:?}",
            lenient.detections
        );
        assert!(
            (lenient.human_score - 0.02).abs() < 1e-6,
            "the human score must be the model's own 0.02, got {}",
            lenient.human_score
        );

        // Raising the detection threshold until nothing is detected, and
        // cutting top-N to one, must leave the score exactly where it was.
        let strict = chunk(0.9, 1);
        assert!(strict.detections.is_empty(), "{:?}", strict.detections);
        assert!(
            (strict.human_score - lenient.human_score).abs() < 1e-6,
            "the detection threshold changed the human score: {} vs {}",
            strict.human_score,
            lenient.human_score
        );
    }

    /// A watched noise class is scored before the detection threshold and the
    /// top-N cut, as the human score is, so `NOISE_THRESHOLD` below the
    /// detection threshold has something to read.
    #[test]
    fn a_watched_noise_class_is_scored_below_the_detection_threshold() {
        let labels = LabelSet::from_entries(
            (0..11)
                .map(|i| {
                    if i == 3 {
                        ("Dog".to_string(), "Dog".to_string())
                    } else {
                        (format!("Species_{i}"), format!("Bird {i}"))
                    }
                })
                .collect(),
        );
        let mut m = BirdNetModel::load_from_bytes(
            TINY_V30_MODEL,
            labels,
            ModelConfig {
                confidence_threshold: 0.9,
                ..ModelConfig::default()
            },
        )
        .expect("tiny V3.0 model loads");
        let audio = audio_with_human_at(0.3); // output 3 (Dog) at 0.3
        let unwatched = m
            .predict_chunk(&audio, "2026-05-19", "09:00:00", 0.0, 3.0, 20)
            .expect("predict");
        assert!(unwatched.detections.is_empty());
        assert!(unwatched.loudest_noise.is_none(), "nothing watched");

        assert_eq!(m.watch_noise_classes(&["dog".to_owned()]), 1);
        let watched = m
            .predict_chunk(&audio, "2026-05-19", "09:00:00", 0.0, 3.0, 20)
            .expect("predict");
        assert!(watched.detections.is_empty(), "{:?}", watched.detections);
        let noise = watched.loudest_noise.expect("the dog is scored");
        assert_eq!(noise.common_name, "Dog");
        assert!(
            (noise.confidence - 0.3).abs() < 1e-6,
            "{}",
            noise.confidence
        );
    }

    /// Counterpart: a label set without a human class scores every chunk 0.0
    /// and says so, however loud the audio is.
    #[test]
    fn a_model_without_a_human_class_never_scores_one() {
        let mut m = load_tiny_v30();
        assert!(!m.has_human_labels());
        let chunk = m
            .predict_chunk(
                &audio_with_human_at(0.99),
                "2026-05-19",
                "09:00:00",
                0.0,
                3.0,
                20,
            )
            .expect("predict");
        assert!((chunk.human_score - 0.0).abs() < f32::EPSILON);

        let m = BirdNetModel::load_from_bytes(
            TINY_V30_MODEL,
            labels_with_a_human_at_3(),
            ModelConfig::default(),
        )
        .expect("tiny V3.0 model loads");
        assert!(m.has_human_labels());
    }

    /// On the logit path the score goes through the same sensitivity-scaled
    /// sigmoid as a detection's confidence, so the two are on one scale.
    #[test]
    fn the_human_score_is_on_the_confidence_scale() {
        let mut m = BirdNetModel::load_from_bytes(
            TINY_V24_MODEL,
            labels_with_a_human_at_3(),
            ModelConfig {
                confidence_threshold: 0.0,
                sensitivity: 1.25,
                ..ModelConfig::default()
            },
        )
        .expect("tiny V2.4 model loads");
        let mut audio = vec![0.5_f32; 144_000];
        audio[0] = 0.9;
        audio[3] = 0.9;
        let chunk = m
            .predict_chunk(&audio, "2026-05-19", "09:00:00", 0.0, 3.0, 20)
            .expect("predict");
        assert!(
            !chunk.detections.iter().any(|d| d.common_name == "Human"),
            "human/sound classes are filtered out of wildlife detections before top-N"
        );
        let bird = chunk
            .detections
            .first()
            .expect("at threshold 0.0 the bird class at index 0 is a detection");
        assert!(
            (chunk.human_score - bird.confidence).abs() < 1e-6,
            "score {} vs bird detection confidence {}",
            chunk.human_score,
            bird.confidence
        );
        assert!(
            (chunk.human_score - compute_confidence(0.9, 1.25, false)).abs() < 1e-6,
            "sensitivity must scale the score as it scales a detection"
        );
    }

    /// ON-9: the class width is read from the model, not assumed, and a
    /// labels file of the wrong length is detectable before any inference.
    #[test]
    fn the_output_dimension_is_the_class_width_of_the_scored_output() {
        let v30 = load_tiny_v30();
        assert_eq!(
            v30.output_dimension(),
            Some(11),
            "the V3.0 predictions output"
        );
        let v24 = load_tiny_v24();
        assert_eq!(v24.output_dimension(), Some(11), "the V2.4 single output");
        let short = BirdNetModel::load_from_bytes(
            TINY_V30_MODEL,
            LabelSet::from_entries(vec![("A".into(), "a".into())]),
            ModelConfig::default(),
        )
        .expect("loads with any labels");
        assert_ne!(
            short.output_dimension(),
            Some(short.labels().len()),
            "a one-label file does not match an eleven-class model"
        );
    }
}

#[cfg(test)]
mod embedding_tests {
    use super::super::{BirdNetModel, LabelSet, ModelConfig, embedding_output_index};

    const TINY_V30: &[u8] = include_bytes!("../../testdata/tiny_v30_test.onnx");
    const TINY_V24: &[u8] = include_bytes!("../../testdata/tiny_v24_test.onnx");

    fn outs(v: &[(&str, Option<usize>)]) -> Vec<(String, Option<usize>)> {
        v.iter().map(|(n, w)| ((*n).to_owned(), *w)).collect()
    }

    fn load(bytes: &[u8]) -> BirdNetModel {
        let labels: Vec<String> = (0..11).map(|i| format!("Sp{i}_Bird {i}")).collect();
        let set = LabelSet::parse(&labels.join("\n")).expect("labels");
        BirdNetModel::load_from_bytes(bytes, set, ModelConfig::default()).expect("loads")
    }

    /// BirdNET+ V3.0 names its embedding `embeddings`; Perch v2 names one
    /// `embedding`. Both are found.
    #[test]
    fn the_conventional_embedding_names_are_found() {
        let v30 = outs(&[("embeddings", Some(1280)), ("predictions", Some(11560))]);
        assert_eq!(embedding_output_index(&v30), Some(0));

        let perch = outs(&[
            ("embedding", Some(1536)),
            ("spatial_embedding", Some(1536)),
            ("spectrogram", Some(128)),
            ("label", Some(14795)),
        ]);
        assert_eq!(embedding_output_index(&perch), Some(0));
    }

    /// **Perch's `spatial_embedding` must never be mistaken for its
    /// embedding.** It is a 16 × 4 × 1536 feature map, not the pooled vector a
    /// chained head consumes, and a downstream classifier handed it would read
    /// 98 304 numbers as though they were 1 536.
    ///
    /// Observed failing with the exact-name test relaxed to `contains`:
    /// `spatial_embedding` matched and, on a model listing it first, was
    /// returned instead of the pooled one.
    #[test]
    fn a_spatial_feature_map_is_not_an_embedding() {
        let reordered = outs(&[
            ("spatial_embedding", Some(1536)),
            ("embedding", Some(1536)),
            ("label", Some(14795)),
        ]);
        assert_eq!(
            embedding_output_index(&reordered),
            Some(1),
            "the pooled `embedding` must win even when the feature map comes first"
        );
    }

    /// A classifier with no embedding output reports none rather than
    /// offering its class head, which a chained classifier would consume as
    /// though it were a feature vector.
    ///
    /// Observed failing with the `position` replaced by `Some(0)`: a V2.4
    /// model with only `predictions` claimed output 0 was its embedding.
    #[test]
    fn a_model_without_an_embedding_output_reports_none() {
        let v24 = outs(&[("predictions", Some(6522))]);
        assert_eq!(embedding_output_index(&v24), None);
        assert_eq!(embedding_output_index(&[]), None);
    }

    /// Against the real fixtures: V3.0 exposes a 1 280-wide embedding, V2.4
    /// exposes none. Measured from the ONNX files, not assumed.
    #[test]
    fn the_fixtures_report_the_embedding_widths_they_actually_have() {
        assert_eq!(load(TINY_V30).embedding_width(), Some(1280));
        assert_eq!(
            load(TINY_V24).embedding_width(),
            None,
            "the V2.4 fixture has only `predictions`"
        );
    }

    /// **The extraction itself**, run against a real ONNX session: the
    /// embedding comes back at its declared width, and is not the class
    /// scores.
    ///
    /// Observed failing with `embed` reading `outputs[0]` unconditionally on
    /// a model whose embedding is not first — it returned 11 values, the
    /// class head's width, instead of 1 280.
    #[test]
    fn embedding_extraction_returns_the_embedding_not_the_scores() {
        let mut model = load(TINY_V30);
        let window = vec![0.1_f32; model.recommended_chunk_samples()];
        let embedding = model.embed(&window).expect("the V3.0 fixture embeds");
        assert_eq!(embedding.len(), 1280, "the declared embedding width");
        assert_ne!(embedding.len(), 11, "that is the class head's width");
    }

    /// Asking a classifier that has none for an embedding is an error naming
    /// what it does have — a chained station misconfigured this way must be
    /// told, not handed the wrong tensor.
    #[test]
    fn embedding_extraction_refuses_a_model_that_has_none() {
        let mut model = load(TINY_V24);
        let window = vec![0.1_f32; model.recommended_chunk_samples()];
        let err = model
            .embed(&window)
            .expect_err("a model with no embedding output must refuse");
        let msg = err.to_string();
        assert!(msg.contains("no embedding output"), "{msg}");
        assert!(
            msg.contains("predictions"),
            "it must name what it does have: {msg}"
        );
    }

    /// The too-short refusal applies to the embedding path too: a chained head
    /// is no less sensitive to the wrong kind of data than a class head.
    #[test]
    fn embedding_extraction_refuses_a_window_that_is_far_too_short() {
        let mut model = load(TINY_V30);
        assert!(
            model.embed(&[0.0_f32; 10]).is_err(),
            "a ten-sample window is not a partial window"
        );
    }
}

#[cfg(test)]
mod class_output_tests {
    use super::class_output_index;

    fn outs(v: &[(&str, Option<usize>)]) -> Vec<(String, Option<usize>)> {
        v.iter().map(|(n, w)| ((*n).to_owned(), *w)).collect()
    }

    /// **The gate Stage 4 exists for.** The real Perch v2 declares four
    /// outputs and its class head is the last. Taken from the actual file
    /// (sha256 `bf0c8467…cefa1f`), not from its model card.
    ///
    /// Observed failing with the selector restored to
    /// `usize::from(outputs.len() > 1)`: it returned 1, `spatial_embedding` —
    /// 98 304 numbers of internal representation, read as though they were
    /// 14 795 class scores.
    #[test]
    fn the_perch_class_head_is_found_among_its_four_outputs() {
        let perch = outs(&[
            ("embedding", Some(1536)),
            ("spatial_embedding", Some(1536)),
            ("spectrogram", Some(128)),
            ("label", Some(14795)),
        ]);
        assert_eq!(class_output_index(&perch, 14_795), 3);
    }

    /// **A zero label count must not be matched by a zero-width output.**
    /// `label_count > 0` guards the width test because "no labels loaded" is
    /// not a width to search for; without it, an output that declares width 0
    /// — a placeholder, or a shape the runtime could not resolve — would be
    /// selected as the class head and the model would be scored against
    /// nothing.
    ///
    /// Observed failing with the guard relaxed to `label_count >= 0`, which is
    /// vacuously true for a `usize`: the width test ran, matched `Some(0)` at
    /// index 0, and returned it instead of falling through to the name test.
    /// That is the mutant `cargo-mutants` reported surviving on this line.
    #[test]
    fn a_zero_label_count_does_not_match_a_zero_width_output() {
        let with_placeholder = outs(&[("zeros", Some(0)), ("predictions", Some(11))]);
        assert_eq!(
            class_output_index(&with_placeholder, 0),
            1,
            "with no labels to match on, the conventional name decides"
        );
        // Its counterpart: a real label count still selects by width, so the
        // gate above cannot pass against a width test that never runs.
        assert_eq!(class_output_index(&with_placeholder, 11), 1);
    }

    /// BirdNET+ V3.0 must keep working: two outputs, the head second.
    #[test]
    fn the_v30_class_head_is_still_the_second_output() {
        let v30 = outs(&[("embeddings", Some(1280)), ("predictions", Some(11560))]);
        assert_eq!(class_output_index(&v30, 11_560), 1);
    }

    /// And V2.4: one output, which is the head.
    #[test]
    fn a_single_output_model_uses_its_only_output() {
        let v24 = outs(&[("output", Some(6522))]);
        assert_eq!(class_output_index(&v24, 6_522), 0);
    }

    /// Two outputs of the same width would make the width test ambiguous, so
    /// the first match wins and the name test never runs. Pinned because the
    /// alternative — preferring the name — would change which head V3.0 uses
    /// if its embedding width ever equalled its label count.
    #[test]
    fn the_first_output_matching_the_label_count_wins() {
        let ambiguous = outs(&[("a", Some(10)), ("b", Some(10))]);
        assert_eq!(class_output_index(&ambiguous, 10), 0);
    }

    /// **Mispaired labels must not be hidden here.** When no output is the
    /// label count, the model is paired with the wrong labels file — a real
    /// condition the doctor reports by comparing those two numbers. Falling
    /// back to the conventional name keeps that check reachable instead of
    /// pre-empting it with a wrong head.
    ///
    /// Observed failing with the name fallback removed: the selector returned
    /// 1 (`spatial_embedding`) for a Perch model whose labels file had the
    /// wrong number of rows, so the doctor would have compared the width of an
    /// embedding against the label count and reported a nonsense mismatch.
    #[test]
    fn a_mispaired_label_file_still_finds_the_head_by_name() {
        let perch = outs(&[
            ("embedding", Some(1536)),
            ("spatial_embedding", Some(1536)),
            ("spectrogram", Some(128)),
            ("label", Some(14795)),
        ]);
        // The operator supplied a label file with the wrong row count.
        assert_eq!(class_output_index(&perch, 11_560), 3, "found by name");
    }

    /// A model matching neither test behaves exactly as it did before this
    /// function existed, so nothing that worked can regress.
    #[test]
    fn an_unrecognisable_model_keeps_the_historical_behaviour() {
        let odd = outs(&[("alpha", Some(7)), ("beta", Some(9))]);
        assert_eq!(class_output_index(&odd, 0), 1, "len > 1 → index 1");
        assert_eq!(class_output_index(&outs(&[("solo", Some(7))]), 0), 0);
    }

    /// A zero label count must not match an output whose width is unknown.
    #[test]
    fn an_unknown_width_never_matches() {
        let unknown = outs(&[("a", None), ("label", Some(5))]);
        assert_eq!(class_output_index(&unknown, 5), 1);
    }
}

#[cfg(test)]
mod input_spec_tests {
    use super::super::{
        DYNAMIC_WINDOW_SAMPLES, InputFormat, InputSpec, infer_sample_rate_from_shape,
        input_spec_from_shape, recommended_chunk_samples_from_shape,
    };

    /// **The gate this whole change exists for.** BirdNET V2.4 declares
    /// `[1, 144_000]` — exactly 48 kHz × 3 s, which is a *sample count*. It is
    /// a waveform model, and the old rule (`sample_rate == 32_000`) called it a
    /// mel model because it is 48 kHz.
    ///
    /// Observed failing with the derivation restored to the sample-rate
    /// comparison: V2.4 came back `MelSpectrogram` and `is_waveform()` false.
    #[test]
    fn a_48khz_birdnet_model_is_a_waveform_model_not_a_mel_one() {
        let spec = input_spec_from_shape(&[1, 144_000]);
        assert_eq!(spec.sample_rate, 48_000);
        assert_eq!(spec.window_samples, 144_000);
        assert_eq!(
            spec.format,
            InputFormat::Waveform,
            "V2.4 takes the waveform"
        );
        assert!(spec.is_waveform());
        assert!(
            (spec.window_secs() - 3.0).abs() < 1e-6,
            "{}",
            spec.window_secs()
        );
    }

    /// Its counterpart: the 32 kHz model was already right, and must stay
    /// right. Without this, a derivation that called *everything* a waveform
    /// would pass the gate above while proving nothing.
    #[test]
    fn a_32khz_model_is_still_a_waveform_model() {
        let spec = input_spec_from_shape(&[1, 96_000]);
        assert_eq!(spec.sample_rate, 32_000);
        assert_eq!(spec.window_samples, 96_000);
        assert_eq!(spec.format, InputFormat::Waveform);
        assert!((spec.window_secs() - 3.0).abs() < 1e-6);
    }

    /// The real V3.0.1 model reports a fully-dynamic shape. Verified against the
    /// genuine 174 MB FP16 artifact (sha256 ae9c42ae…61f8928): `[1, 1]` → 32 kHz,
    /// 96 000 samples, waveform, 3.0 s.
    #[test]
    fn the_dynamic_shape_the_real_v30_model_reports_is_a_waveform_window() {
        for shape in [vec![1usize], vec![1, 1], vec![1, 1, 1]] {
            let spec = input_spec_from_shape(&shape);
            assert_eq!(spec.sample_rate, 32_000, "{shape:?}");
            assert_eq!(spec.window_samples, DYNAMIC_WINDOW_SAMPLES, "{shape:?}");
            assert_eq!(spec.format, InputFormat::Waveform, "{shape:?}");
            assert!((spec.window_secs() - 3.0).abs() < 1e-6, "{shape:?}");
        }
    }

    /// Rank alone does not make a mel: `[1, 1, N]` is a waveform with a
    /// leading batch and channel. Only a middle dimension above one can be a
    /// band count.
    #[test]
    fn a_rank_three_shape_with_one_channel_is_still_a_waveform() {
        let spec = input_spec_from_shape(&[1, 1, 144_000]);
        assert_eq!(spec.format, InputFormat::Waveform);
        assert_eq!(spec.window_samples, 144_000);
    }

    /// A genuine mel shape is recognised as one — and its window is **not**
    /// read off the frame count.
    ///
    /// Observed failing with `window_samples` taken from the shape: it came
    /// back 282, claiming a six-millisecond window for a model wanting
    /// seconds.
    #[test]
    fn a_mel_shape_is_recognised_without_mistaking_frames_for_samples() {
        let spec = input_spec_from_shape(&[1, 128, 282]);
        assert_eq!(
            spec.format,
            InputFormat::MelSpectrogram {
                n_mels: 128,
                n_frames: 282
            }
        );
        assert!(!spec.is_waveform());
        assert_ne!(
            spec.window_samples, 282,
            "a frame count is not a sample count"
        );
        assert_eq!(spec.window_samples, DYNAMIC_WINDOW_SAMPLES);
        assert_eq!(
            spec.tensor_len(),
            128 * 282,
            "the tensor holds every mel cell"
        );
    }

    /// **The guard that would have caught the V2.4 misrouting on day one.**
    /// A slice under half the expected width is not a short final chunk; it is
    /// different data. Silently zero-filling it turns a category error into a
    /// confident wrong answer, which is exactly what happened: a 36 096-value
    /// mel padded into a 144 000-wide waveform tensor, 75 % zeros, no error.
    ///
    /// Observed failing with the length check removed: the call returned a
    /// tensor instead of an error.
    #[test]
    fn a_slice_far_too_short_to_be_a_partial_window_is_refused() {
        let labels: Vec<String> = (0..11).map(|i| format!("Sp{i}_Bird {i}")).collect();
        let set = super::LabelSet::parse(&labels.join("\n")).expect("labels");
        let model = super::BirdNetModel::load_from_bytes(
            include_bytes!("../../testdata/tiny_v24_test.onnx"),
            set,
            super::ModelConfig::default(),
        )
        .expect("tiny V2.4 loads");

        // The exact size the default mel produced for this model.
        let mel_sized = vec![0.0_f32; 36_096];
        let err = model
            .build_input_tensor(&mel_sized)
            .expect_err("a quarter-width slice must be refused");
        let msg = err.to_string();
        assert!(msg.contains("36096"), "{msg}");
        assert!(msg.contains("144000"), "{msg}");
        assert!(
            msg.contains("mel spectrogram"),
            "the error must name the likely cause: {msg}"
        );

        // A genuinely ragged final chunk is still padded, not refused — the
        // guard must not break the case padding exists for.
        let short_tail = vec![0.0_f32; 140_000];
        assert!(
            model.build_input_tensor(&short_tail).is_ok(),
            "a short final chunk must still pad"
        );
        // And an exact window is fine.
        let exact = vec![0.0_f32; 144_000];
        assert!(model.build_input_tensor(&exact).is_ok());

        // Both sides of the boundary itself, because the rule is `len * 2 <
        // expected` and a test that only ever asks about a quarter-width slice
        // and a nearly-full one never says which way *exactly half* falls.
        // Half is the last accepted width: 1.5 s of a 3 s window is a short
        // chunk, not a different kind of data.
        //
        // Observed failing with `<` relaxed to `<=`: the 72 000-sample call
        // came back an error, which is the mutant `cargo-mutants` reported
        // surviving on this line.
        let exactly_half = vec![0.0_f32; 72_000];
        assert!(
            model.build_input_tensor(&exactly_half).is_ok(),
            "exactly half the window is the widest slice still treated as ragged"
        );
        let one_under_half = vec![0.0_f32; 71_999];
        assert!(
            model.build_input_tensor(&one_under_half).is_err(),
            "one sample below half must fall on the refusing side"
        );
    }

    /// `tensor_len` is what a caller must size its slice against, and it
    /// differs from the audio window for a mel model — which is precisely the
    /// distinction whose absence let a 36 096-value mel be padded into a
    /// 144 000-wide waveform tensor.
    #[test]
    fn the_tensor_width_and_the_audio_window_are_separate_numbers() {
        let wave = input_spec_from_shape(&[1, 144_000]);
        assert_eq!(wave.tensor_len(), wave.window_samples);

        let mel = InputSpec {
            sample_rate: 48_000,
            window_samples: 144_000,
            format: InputFormat::MelSpectrogram {
                n_mels: 128,
                n_frames: 282,
            },
        };
        assert_eq!(mel.tensor_len(), 36_096);
        assert_ne!(
            mel.tensor_len(),
            mel.window_samples,
            "collapsing these two is the bug this type exists to prevent"
        );
    }

    /// **Stage 4 did not change what a one-classifier station chunks to.**
    /// `run_daemon` used to set the chunk length from
    /// `recommended_chunk_secs()`; it now sets it from the registry's longest
    /// window, which is `input_spec().window_samples` over the same rate. For
    /// every waveform shape this project loads those are the same two numbers,
    /// so a station that has not asked for a second opinion — every station
    /// today — cuts exactly the chunks it cut before.
    ///
    /// Observed failing with `input_spec_from_shape`'s waveform arm returning
    /// `DYNAMIC_WINDOW_SAMPLES` in place of the shape's own length: `[1,
    /// 96_000]` reported a 144 000-sample window against a recommendation of
    /// 96 000, so a V3.0 station would have started chunking 4.5 s where it had
    /// chunked 3.0 s.
    #[test]
    fn the_window_and_the_chunk_recommendation_agree_on_every_waveform_shape() {
        let shapes: [&[usize]; 8] = [
            &[1, 144_000],    // V2.4, fixed
            &[1, 96_000],     // V3.0, fixed
            &[1, 160_000],    // Perch v2, 5 s at 32 kHz
            &[1, 1, 144_000], // rank-3 waveform
            &[1],             // fully dynamic
            &[1, 1],
            &[1, 1, 1],
            &[1, 1024], // BattyBirdNET, fed v2.4 embeddings
        ];
        for shape in shapes {
            let spec = input_spec_from_shape(shape);
            assert_eq!(
                spec.format,
                InputFormat::Waveform,
                "{shape:?} belongs in this list only if it is a waveform shape"
            );
            assert_eq!(
                spec.window_samples,
                recommended_chunk_samples_from_shape(shape),
                "{shape:?}: the registry's window and the chunk recommendation must agree"
            );
            assert_eq!(
                spec.sample_rate,
                infer_sample_rate_from_shape(shape),
                "{shape:?}: and so must the rate each is divided by"
            );
        }
    }

    /// Its counterpart, without which the gate above would pass against an
    /// `input_spec_from_shape` that had simply delegated every shape to
    /// `recommended_chunk_samples_from_shape`.
    ///
    /// A mel shape is the one place the two deliberately disagree.
    /// `recommended_chunk_samples_from_shape` reads the trailing dimension,
    /// which for `[1, 128, 282]` counts spectrogram *columns* and would claim a
    /// 282-sample — six millisecond — window. `input_spec_from_shape` refuses
    /// that reading and reports the dynamic default. No model in this project
    /// takes mel input today; this pins which of the two the daemon gets when
    /// one does.
    ///
    /// Observed failing with the mel arm delegating to
    /// `recommended_chunk_samples_from_shape`: the window became 282 samples
    /// while the waveform gate above stayed green, which is the blind spot this
    /// counterpart exists to close.
    /// **A single spectrogram column is not a spectrogram.** The mel arm asks
    /// for `n_mels > 1 && n_frames > 1`, and the `n_frames` half of that had
    /// nothing asserting it: every mel case in these tests has many frames, and
    /// every waveform case has `n_mels == 1`, so a shape with real mel bands
    /// and exactly one frame was covered by neither.
    ///
    /// `[1, 128, 1]` is degenerate either way, and what matters is which way it
    /// resolves: as a waveform shape it gets the dynamic default, and as a mel
    /// shape it would claim a one-column spectrogram, which nothing in this
    /// pipeline can produce or consume.
    ///
    /// Observed failing with `*n_frames > 1` relaxed to `>= 1`: `[1, 128, 1]`
    /// came back `MelSpectrogram { n_mels: 128, n_frames: 1 }`. That is the
    /// mutant `cargo-mutants` reported surviving at column 59 of this arm; its
    /// `n_mels` counterpart already dies to the `[1, 1, 144_000]` row above.
    #[test]
    fn a_single_frame_is_not_a_mel_shape() {
        for shape in [&[1_usize, 128, 1][..], &[1, 64, 1]] {
            let spec = input_spec_from_shape(shape);
            assert_eq!(
                spec.format,
                InputFormat::Waveform,
                "{shape:?} has one frame, so the mel arm must not claim it"
            );
        }
        // Its counterpart, so this gate cannot pass against a mel arm that
        // never matches anything: two real frames still resolve to mel.
        assert!(matches!(
            input_spec_from_shape(&[1, 128, 2]).format,
            InputFormat::MelSpectrogram { .. }
        ));
    }

    #[test]
    fn a_mel_shape_is_where_the_window_and_the_chunk_recommendation_part() {
        let cases: [(&[usize], usize); 2] = [(&[1, 128, 282], 282), (&[1, 64, 511], 511)];
        for (shape, frames) in cases {
            let spec = input_spec_from_shape(shape);
            assert!(
                matches!(spec.format, InputFormat::MelSpectrogram { .. }),
                "{shape:?} is meant to be a mel shape, got {:?}",
                spec.format
            );
            assert_eq!(
                recommended_chunk_samples_from_shape(shape),
                frames,
                "{shape:?}: the chunk recommendation reads the trailing dimension"
            );
            assert_eq!(
                spec.window_samples, DYNAMIC_WINDOW_SAMPLES,
                "{shape:?}: the window must not be a column count"
            );
        }
    }
}
