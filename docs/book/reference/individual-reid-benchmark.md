# BirdNET+ V3.0.1 Embedding Benchmark — Individual Bird Re-Identification Gate

This page records the empirical ground-truth benchmark that gated BirdNet-Behavior's embedding features (Phase 8.2). Rather than assuming that cosine similarity over species-classifier embeddings identifies individual birds, we measured BirdNET+ V3.0.1's 1,280-dimensional embeddings end-to-end against a peer-reviewed dataset of marked individuals.

## Dataset & Methodology

* **Benchmark dataset:** Dan Stowell, Tereza Petrusková, Martin Šálek, & Pavel Linhart (2019), *"Automatic acoustic identification of individuals: Improving generalisation across species and recording conditions"*, *Journal of the Royal Society Interface* (`doi:10.1098/rsif.2018.0940`, Zenodo record [`1413495`](https://zenodo.org/records/1413495), CC-BY-4.0).
* **Model & pipeline:** `BirdNET+_V3.0_Global_12K_FP16.onnx` (`birdnet-v3`, output tensor `embeddings [B, 1280]`) executed through BirdNet-Behavior's exact production audio pipeline (`birdnet_core::audio::decode` → `resample` 44.1 kHz → 32 kHz → 3.0 s windows → L2-normalized mean embedding).
* **Splits evaluated (1,977 unique field recordings, 473,759 ground-truth pairs):**
  1. **Little Owl (*Athene noctua*) — Across-Year:** 16 marked individuals, 545 Year-1 train clips vs. 407 Year-2 test clips (`13,890` same-individual pairs, `207,925` different-individual pairs). Stereotyped territorial calls.
  2. **Tree Pipit (*Anthus trivialis*) — Within-Year:** 10 marked individuals, 409 train clips vs. 303 held-out test clips (`12,641` same, `111,286` different). Complex multi-syllable passerine song.
  3. **Tree Pipit (*Anthus trivialis*) — Across-Year:** 10 marked individuals, 409 Year-1 train clips vs. 313 Year-2 test clips (`12,598` same, `115,419` different).

### Reproduction

Download `csv.zip`, `littleowl-fg.zip`, and `pipit-fg.zip` from Zenodo `1413495`, unzip them into `$REID_DIR`, and run:

```bash
BIRDNET_REQUIRE_MODEL=1 \
BIRDNET_TEST_MODEL=/path/to/BirdNET+_V3.0_Global_12K_FP16.onnx \
BIRDNET_TEST_LABELS=/path/to/BirdNET+_V3.0_Global_12K_Labels.csv \
BIRDNET_TEST_REID_DIR="$REID_DIR" \
cargo test --test v301_geomodel_v4_e2e v301_individual_reid_ground_truth_benchmark -- --nocapture
```

---

## Empirical Results

### 1. Zero-Shot Cosine Verification (`f32` vs. IEEE-754 `f16` Storage)

| Split | Marked Indiv. | Same / Diff Pairs | ROC-AUC (`f32`) | EER (@ cosine) | TPR @ 1% FPR | TPR @ 5% FPR | Same Cosine (mean ± sd) | Diff Cosine (mean ± sd) | ROC-AUC (`f16`) | Max `f16` Cosine Drift |
|---|---:|---:|---:|---:|---:|---:|---|---|---:|---:|
| **Little Owl — Across-Year** | 16 | 13,890 / 207,925 | **0.5796** | **44.64%** (`0.843`) | **5.26%** | **14.25%** | `0.816 ± 0.143` | `0.787 ± 0.143` | 0.5796 | `2.18e-4` |
| **Tree Pipit — Within-Year** | 10 | 12,641 / 111,286 | **0.5315** | **47.76%** (`0.658`) | **1.29%** | **6.35%** | `0.646 ± 0.136` | `0.633 ± 0.135` | 0.5315 | `2.59e-4` |
| **Tree Pipit — Across-Year** | 10 | 12,598 / 115,419 | **0.5169** | **48.74%** (`0.643`) | **0.86%** | **5.26%** | `0.633 ± 0.138` | `0.626 ± 0.137` | 0.5169 | `2.13e-4` |

### 2. Pure-Rust Few-Shot Linear Probe (`LinearProbe`) & Unsupervised UPGMA Clustering

| Split | Chance Baseline | 5-Shot Top-1 Acc | 10-Shot Top-1 Acc | Full-Train Top-1 Acc | UPGMA Clusters (@EER) | Individual Purity | Mean Silhouette |
|---|---:|---:|---:|---:|---:|---:|---:|
| **Little Owl — Across-Year** | 6.25% (1/16) | 16.7% (68/407) | 20.9% (85/407) | 21.9% (89/407) | 14 | 29.2% | `0.440` |
| **Tree Pipit — Within-Year** | 10.0% (1/10) | 22.4% (68/303) | 18.2% (55/303) | 19.5% (59/303) | 39 | 30.0% | `0.145` |
| **Tree Pipit — Across-Year** | 10.0% (1/10) | 17.9% (56/313) | 17.3% (54/313) | 13.7% (43/313) | 35 | 39.0% | `0.195` |

---

## Scientific Verdict & Engineering Policy

1. **Zero-shot cosine similarity on BirdNET+ V3.0.1 embeddings does NOT prove individual identity.**
   Even on stereotyped territorial Little Owl calls, two *different* individuals average `0.787 ± 0.143` cosine similarity against `0.816 ± 0.143` for the *same* individual (`EER = 44.64%` at `cos = 0.843`). Because BirdNET+ V3.0.1 is trained to classify *species*, its penultimate representation deliberately collapses much of the within-species individual variation while preserving vocalization type and recording-environment acoustics (hence Little Owl UPGMA reaches silhouette `0.440` with only `29.2%` individual purity).
2. **Consequence for BirdNet-Behavior's API & UI:**
   * BirdNet-Behavior **refuses** to display an automated "Same Individual" badge or probability derived from raw cosine similarity.
   * All similarity responses (`/api/v2/embeddings/similar`) report **within-species empirical null calibration** (percentile, Phipson & Smyth exact right-tail p-value `(k + 1) / (n + 1)`, and robust MAD z-score) strictly isolated by `(sci_name, model_sha256, embedding_dim)`, alongside separately auditable context fields and an explicit benchmark disclosure.
3. **What BirdNET+ V3.0.1 embeddings ARE well-suited for:**
   * **Lossless compact `f16` storage (`2,560 bytes/detection`):** IEEE-754 binary16 serialization introduces `<= 2.6e-4` cosine drift and `0.0000` ROC-AUC delta relative to `f32`, costing ~25 MB per 10,000 detections in SQLite (`detection_embeddings`) and syncing cleanly to DuckDB `FLOAT[1280]` for vectorized `array_cosine_similarity` queries.
   * **Acoustic / vocal-type search & clustering:** Rapidly finding acoustically similar clips (song types, call types, or recurring false-positive noise sources) for human spectrogram and audio review.
   * **Few-shot linear probes (`LinearProbe`):** Training lightweight pure-Rust L2-regularized classifiers on 5–20 labeled examples for custom vocalization types, call subtypes, local dialects, or non-BirdNET acoustic events (always stamped with `model_sha256` and `embedding_dim` provenance).
