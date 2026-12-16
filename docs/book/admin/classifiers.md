# Running More Than One Classifier

Your station always runs one classifier — BirdNET, the thing that makes it a BirdNET station. This page is about running a **second** one beside it, and what the station does with two opinions about the same three seconds of audio.

You do not need this. One classifier is the supported, tested, default configuration, and most stations should stay there. Read on if you are in the tropics, where Google Perch v2 is materially better than BirdNET, or if you want a second opinion recorded on every detection. The first section is about the one classifier every station has: which one a new station gets, and what changing it involves.

## Choosing and changing the primary classifier

A new install runs **BirdNET+ V3.0.1 Global 12K with BirdNET+ Geomodel V4.0** (3.0 s windows at 32 kHz, 11 725 classes, Apache-2.0); **BirdNET V2.4 with its range (occurrence) filter v2** (the network BirdNET-Pi and birdnet-go run) is an explicit opt-in choice. The two are never mixed: the V2.4 range filter is indexed like the V2.4 labels and means nothing to another network, and Geomodel V4.0 is joined deterministically by `birdnet_id` through its own label file.

| Where | Choose V2.4 on a new station | What decides an existing station |
|---|---|---|
| Bare metal | `install.sh --classifier birdnet-v24`, or `BIRDNET_CLASSIFIER=birdnet-v24` | the classifier `/etc/birdnet/birdnet.conf` names; a `--classifier` that disagrees is reported as not applied |
| Docker | `BIRDNET_CLASSIFIER=birdnet-v24` in `.env` | the classifier already on the volume (an explicit `BIRDNET_CLASSIFIER` overrides it) |
| macOS | the same installer flag | the same rule as bare metal |

On bare metal the rule, first match: an existing config keeps the classifier it names (only a config whose `MODEL_PATH` is the V2.4 file the installer manages counts as V2.4; every other existing config is treated as V3.0); otherwise `--classifier`, then `BIRDNET_CLASSIFIER`; otherwise, if a V3.0 or V2.4 model file is already in the model folder (a station restored from a backup of its data without its config), that model; otherwise BirdNET+ V3.0.1 (`birdnet-v3`). One `Classifier:` line in the install output says which was chosen and why. [Installation](../getting-started/installation.md#which-classifier-a-new-install-runs) and [Running with Docker](../getting-started/docker.md) have the details and say where the files come from.

**Changing a running station is deliberate, never automatic.** No install, update, repair or reinstall does it, because the history would then hold rows two different networks scored. Rows already stored keep their old scores and names, and a species the two label files name differently appears under both names. If you do want to change:

1. Install the target classifier's files (see *Installing one* below), e.g. `birdnet-v24` + `birdnet-v24-range-v2`, `birdnet-v3` + `birdnet-v3-geomodel`, or the low-RAM pair `birdnet-v3-pruned` + `birdnet-v3-geomodel-int8`.
2. Switch with `sudo birdnet-behavior --switch-classifier <ID>` (which SHA-256-verifies the installed files, backs up `birdnet.conf`, and atomically updates `MODEL_PATH`, `LABELS_PATH`, and `METADATA_*`), or point the station at them manually in its configuration, then restart and run `birdnet-behavior --doctor`. Moving to V2.4 manually:

   ```ini
   MODEL_PATH=<model dir>/birdnet-v24.onnx
   LABELS_PATH=<model dir>/birdnet-v24_labels.txt
   METADATA_MODEL_PATH=<model dir>/birdnet-v24-range-v2.onnx
   # no METADATA_LABELS_PATH: the range filter needs none, so remove a geomodel's label file from here
   ```

   with `CONFIDENCE`, `SENSITIVITY` and `PRIVACY_RANK` as [Same audio, same detections](../guides/parity.md) describes. In Docker, set `BIRDNET_CLASSIFIER=birdnet-v24` (or `birdnet-v3`) and recreate the container.

## What a second classifier buys, and what it costs

Every classifier routed to a recording runs on **every chunk of it**. Two classifiers mean two inferences per chunk, which on a Raspberry Pi is the expensive part of the whole pipeline. In exchange:

- **A species only one of the two models knows is now heard.** The results are a union, not an intersection.
- **Each detection records which classifier produced it**, and how many classifiers reported that species in that chunk.
- **Nothing is lost.** A model that reports a species alone still produces a detection.

The cost is real and worth measuring before you commit to it: check the daemon's CPU use for a day with one classifier, then compare.

## Installing one

The station carries a small catalogue of classifiers it knows how to fetch and verify. **Settings → Capture → Bird-identifying model** (and step 2 of the setup wizard) lists every catalogue file the station is set up for — the classifier its configuration names (BirdNET+ V3.0.1 on a V3.0.1 or unconfigured station; BirdNET V2.4 on a V2.4 station), a second classifier such as Perch, and the occurrence filter that belongs to that classifier — each with what the running station is doing with it: *In use*, *Installed — restart to use it*, *Not installed*, *Damaged* (its file is not the one the catalogue pins), or *Not used* with the station's reason (a filter with no coordinates, a classifier too big for the memory allowed or that no route reaches). One button installs or repairs every file that needs it, then offers the restart. A file the configuration names that is not the catalogue's, at the name an install gives it, is yours and is not offered. A filter installed there is used from the next start even though no setting names it: when nothing names an occurrence filter (`METADATA_MODEL_PATH` unset or commented out, no `BIRDNET_METADATA_MODEL`), the station uses the one that belongs to its classifier when it is installed beside it and verifies, with the geomodel's labels file unless `METADATA_LABELS_PATH` names one. The service cannot write its own configuration file, so this is how a filter installed from the browser, or by `install.sh repair` after the installer's download failed, reaches the detector; set `METADATA_MODEL_PATH` to choose another, or to `off` (or `none`) to run without a filter on purpose: the station then loads none, adopts none and raises no warning about it. The rest of the catalogue below is installed from the command line. To see the catalogue, with where each model comes from, its licence and where that licence was read, and the taxonomy its labels follow where that is known:

```bash
birdnet-behavior --install-model list
```

The licences differ: BirdNET+ V3.0.1, Geomodel V4.0, and Perch v2 are **Apache-2.0**, while BirdNET V2.4 and its range filter are **CC BY-NC-SA 4.0** (non-commercial). A licence the catalogue cannot cite from a source is printed as not recorded, and so is a labels file's taxonomy edition.

To install one:

```bash
# Docker: BIRDNET_MODEL_DIR is already /data/model in the container
docker compose exec birdnet birdnet-behavior --install-model perch-v2

# Bare metal: the installer's model folder is <data dir>/models. --install-model
# writes beside the database its config names, or to BIRDNET_MODEL_DIR (or MODEL_DIR
# in birdnet.conf). Name the folder, and run as the service user, who owns it:
SVC=$(systemctl show -p User --value birdnet-behavior)
sudo -u "$SVC" env BIRDNET_MODEL_DIR="$(getent passwd "$SVC" | cut -d: -f6)/BirdNet-Behavior/models" \
    birdnet-behavior --install-model perch-v2
```

There is no `birdnet` user on a bare-metal station: the installer runs the service as the account that ran `sudo`, and `systemctl show -p User --value birdnet-behavior` prints it.

What it can install:

| id | what | it replaces or joins |
|---|---|---|
| `birdnet-v3` | BirdNET+ V3.0.1 Global 12K FP16 (~174 MB, 32 kHz, 3.0 s windows, 11 725 classes, Apache-2.0). The default for a new station | the primary |
| `birdnet-v3-geomodel` | BirdNET+ Geomodel V4.0 Global 17K FP16 (~19 MB, Apache-2.0), the V3.0.1 species-occurrence filter, with its own labels file | `METADATA_MODEL_PATH` and `METADATA_LABELS_PATH`, with V3.0.1 |
| `birdnet-v3-pruned` | Low-RAM pruned BirdNET+ V3.0.1 Global 12K FP16 (~72 MB, ~324 MiB peak RSS, Apache-2.0) for 1 GB boards | **replaces** the primary |
| `birdnet-v3-geomodel-int8` | INT8 quantized BirdNET+ Geomodel V4.0 (~9.9 MB, Apache-2.0) for low-RAM boards | `METADATA_MODEL_PATH` and `METADATA_LABELS_PATH`, with `birdnet-v3-pruned` |
| `birdnet-v24` | BirdNET V2.4, the network BirdNET-Pi and birdnet-go run (~54 MB, 48 kHz, 3 s windows, CC BY-NC-SA 4.0), with the label file written by the binary itself (below) | **replaces** the primary |
| `birdnet-v24-range-v2` | the V2.4 species-occurrence filter, v2 (~30 MB, CC BY-NC-SA 4.0; BirdNET-Pi's default is v1, which is not hosted as ONNX and so is not in the catalogue) | `METADATA_MODEL_PATH`, with V2.4 only |
| `perch-v2` | Google Perch v2 (~409 MB, 32 kHz, 5 s windows, Apache-2.0) | runs **beside** the primary, at its own sample rate (below) |

The installers do this for you — `install.sh`, the macOS installer and the container all install every model through this one command, on every install, update, repair and container start (V2.4 and its range filter, or V3.0 and its geomodel). To make an older station report what BirdNET-Pi would, install `birdnet-v24` and `birdnet-v24-range-v2` and follow [Same audio, same detections](../guides/parity.md).

This runs in the foreground and exits — deliberately. It is a several-hundred-megabyte download that takes hours on the uplink a field station has, and you should be able to watch it, interrupt it, and see it fail. The web interface's button installs only the files the station is set up for (one install at a time, on its own thread, with progress); adding a classifier the configuration does not name is done here, and then in the configuration.

Three things it does before and while it downloads:

- **Checks free space first**, with a 512 MiB margin on top of the file. Filling the card stops the station recording, which is worse than not having the classifier. A filesystem that will not say how much space it has counts as no space rather than plenty.
- **Verifies as the bytes arrive.** The sha256 of each file is compiled into the binary — not fetched alongside it — so the checksum is a promise this project makes rather than one the download site makes. The digest is computed while streaming, so even a 409 MB model (such as Perch v2) never has to fit in a 1 GB board's memory at once.
- **Never leaves a half-file the station would load.** Unverified bytes carry a `.download` name; the file is renamed into place only after the whole of it hashes to the pin.

On a bad line it neither hangs nor starts over. Each origin gets 30 s to connect, and a transfer that sends nothing for 60 s is abandoned (`BIRDNET_MODEL_CONNECT_TIMEOUT`, `BIRDNET_MODEL_STALL_TIMEOUT`). What arrived is kept, and the next attempt — at the same origin or the next, in this run or the next one — asks for the rest with an HTTP `Range` request; a resumed file that then fails its hash is thrown away and fetched once more from the start. The origins are tried in three rounds, 30 and then 90 s apart (`BIRDNET_MODEL_RETRY_WAITS`; `""` is one round). An origin that answers 404 or serves the wrong file is not asked again; a full disk stops at once. Progress is printed every ten seconds, so `docker compose logs` shows a large model download moving. A running station repeats this by itself for a file that is missing or damaged: the full rounds once, then one round an hour (`BIRDNET_MODEL_REPAIR_INTERVAL`), with the state on Today, Station health, `/api/v2/health` (`model_files`) and `birdnet_model_file_state`.

With `--from-file PATH`, the model is copied from a file already on the machine instead of downloaded, and held to the same size and sha256; a file that differs is refused and nothing is installed. `BIRDNET_MODEL_MIRROR` names a site's own mirror, tried before everything else: each file is asked for as `<mirror>/<the name it is installed under>`, so a web server over a folder this command filled is a mirror, and what it serves is held to the same pins.

Running it again is cheap on the network: a file already in place is hashed (in full: this is what you run when something is wrong) and **not fetched again** when its sha256 matches, while a truncated or substituted file under the right name is fetched afresh. Beside each file it writes `<name>.verified` — the sha256 it hashed to, with the size, modification time and inode the file had — which is how the station and its dashboard answer "is this installed" without re-reading hundreds of megabytes: the record is believed only while those three still match. The station re-hashes every installed model once in the background at each start, because a card can damage a file without changing any of them, and logs a warning naming the model and the command that reinstalls it.

Files land in the folder named by `BIRDNET_MODEL_DIR`, else `MODEL_DIR` in the config file, else `/data/model` when that folder exists, else a `models` folder beside the database. The same catalogue is readable over the API at `GET /api/v2/models/catalog`.

**Where the files come from.** Every file has an ordered list of origins, and the sha256 and size of each file is compiled into the binary, so every origin is held to the same pins. `--install-model list` prints them in the order they are tried:

| id | first | then |
|---|---|---|
| `birdnet-v3` (model and labels) | this project's `models-v3.0.1` release | Zenodo record 24362980 |
| `birdnet-v3-pruned` (model and labels) | `models-v3.0.1` | Zenodo record 24362980 |
| `birdnet-v3-geomodel` (model and labels) | `models-v3.0.1` | the `birdnet-team/geomodel` v4.0 release |
| `birdnet-v3-geomodel-int8` (model and labels) | `models-v3.0.1` | the `birdnet-team/geomodel` v4.0 release |
| `birdnet-v24` | this project's `models-v2.4` release | birdnet-go's ONNX build on Hugging Face, at a pinned revision |
| `birdnet-v24-range-v2` | `models-v2.4` | the `tphakala/birdnet-go` repository, at a pinned commit |
| `perch-v2` | this project's `models-perch-v2` release | Hugging Face, `justinchuby/Perch-onnx` at a pinned revision |

A station that holds V3.0.1 files under their publishers' names (`BirdNET+_V3.0_Global_12K_FP16.onnx` and the rest) has them adopted in place when `--install-model birdnet-v3` / `birdnet-v3-geomodel` verify them — a hard link under the new name, so nothing is downloaded and no second copy is made — and the next `install.sh update` points the config at the new names and removes the old ones; the container does the same at its next start. The V2.4 **labels are not downloaded**: the binary writes `birdnet-v24_labels.txt` itself, verified against a digest, with BirdNET-Pi's English names on V2.4's class order. birdnet-go's own label file, which the model is published with, names 460 of the 6 522 classes differently from BirdNET-Pi (Pica pica is "Eurasian Magpie" in one and "Common Magpie" in the other), and a station that imported a BirdNET-Pi history would otherwise hold one species under two names. A station that installed birdnet-go's label file (before 0.18.0) keeps it: that file is accepted by its own digest, because it names the same classes in the same order, and replacing it would put those 460 species under two names in that station's history. Any other file under that name is rewritten from the binary. The three files a V2.4 station has are `birdnet-v24.onnx`, `birdnet-v24_labels.txt` and `birdnet-v24-range-v2.onnx`. **Perch's labels are not downloaded either:** Google publishes the model's 14 795 classes as a bare list, and the ONNX conversion ships none, so the binary writes `perch-v2_labels.csv` itself, in the form the station reads and in the model's own order. The two files a Perch install adds are `perch-v2.onnx` and `perch-v2_labels.csv`.

**Perch's release is `models-perch-v2`**, published on 2026-11-26. It holds `perch-v2.onnx` (409 148 616 bytes, sha256 `bf0c8467a924cb074663970ca4a0ab1e143602121930209657d0dff5d5cefa1f`: a byte-for-byte copy, renamed, of `perch_v2.onnx` at `justinchuby/Perch-onnx` revision `da88bf8c`), a `SHA256SUMS`, the Apache License 2.0 text, and a notice crediting Google's Perch 2.0 and the ONNX conversion and saying that the file is a conversion of Google's model, not Google's own file. The labels are not in it: the binary carries them. On the licence: both Hugging Face repositories (`justinchuby/Perch-onnx` and the TensorFlow model it names as its base, `cgeorgiaw/Perch`) declare `license: apache-2.0` in their model card's metadata, and neither carries a LICENSE or NOTICE file (read 2026-11-25); Google's own page for the model, `kaggle.com/models/google/bird-vocalization-classifier`, read on 2026-11-26, says "Licensed under the Apache License, Version 2.0" and names this ONNX conversion. This project is not affiliated with or endorsed by Google.

> Labels are positional against a model's output, so a wrong file reports species under other species' names at full confidence — a failure with no symptom at all. That is why the binary carries Perch's list (`crates/birdnet-core/data/labels/perch-v2.csv`, with its provenance in the README beside it) instead of leaving you to find and reshape one: the position of the one class that could be checked was checked against the real model (a magpie recording puts the model's largest output on class 10 397, which is *Pica pica*). If you supply a file of your own for a Perch model it must have exactly 14 795 rows in the model's order, and a `sci_name,com_name` header line; Google's own file has neither the header nor Unix line endings, and the station will not recognise it.

## Configuring it

Up to **three** classifiers total. The primary is always loaded and is whatever `BIRDNET_MODEL` / `BIRDNET_LABELS` already point at.

```ini
# Name the primary, if you want it called something other than `birdnet`
# in routes and on detections.
MODEL_ID=birdnet
MODEL_THRESHOLD=
MODEL_SAMPLE_RATE=
MODEL_OUTPUT_SCALE=

# The second classifier. Each needs its OWN labels file. (<model dir> is
# /data/model in Docker and <data dir>/models on bare metal.)
MODEL_2_PATH=<model dir>/perch-v2.onnx
MODEL_2_LABELS=<model dir>/perch-v2_labels.csv
MODEL_2_ID=perch
MODEL_2_THRESHOLD=0.35
MODEL_2_SAMPLE_RATE=32000
MODEL_2_OUTPUT_SCALE=

# A third, if you have one.
MODEL_3_PATH=
MODEL_3_LABELS=
MODEL_3_ID=
MODEL_3_THRESHOLD=
MODEL_3_SAMPLE_RATE=
MODEL_3_OUTPUT_SCALE=
```

Every key also exists as `BIRDNET_MODEL_2_PATH` and so on in the environment; see `.env.example`.

**`MODEL_n_SAMPLE_RATE` is not optional for Perch.** Its tensor declares `[-1, 160000]`, which is 5 s at 32 kHz and equally 3⅓ s at 48 kHz — nothing in the shape distinguishes them, so it has to be told. BirdNET's own shapes are unambiguous, and the station derives those for itself.

**`MODEL_n_OUTPUT_SCALE`** (and `MODEL_OUTPUT_SCALE` for the primary) says how a classifier's scores become confidences: `logit` (through a sigmoid with BirdNET-Pi's `SENSITIVITY` slope, as BirdNET V2.4's are), `probability` (already calibrated probabilities, untouched at `SENSITIVITY=1.0` and shifted in logit space otherwise, as BirdNET+ V3.0's are) or `softmax` (a share of one softmax over every class, as Perch's are; see below). Leave it unset for those three models: the station recognises their input shapes and knows the answer. A model of any other shape is **refused at start-up** until this is set, and the journal and `--doctor` name the key; reading an unknown model's scores the wrong way would give it confidences that mean nothing, with no other symptom. Take the value from the model's own documentation. When it is set, it wins over the shape.

**`MODEL_n_THRESHOLD`** (and `MODEL_THRESHOLD` for the primary) holds that classifier's detections to its own confidence bar, whether it is below the station's or above it. Leave it unset to use the station's. A per-species threshold still overrides either.

## What Perch's scores mean

BirdNET V2.4's scores are one independent yes-or-no per species, put through a sigmoid; V3.0's are already probabilities. **Perch's are neither.** Its classifier is trained with a *softmax* over all 14 795 classes (Hamer et al., [Perch 2.0](https://arxiv.org/abs/2508.04665), §2.3, who chose it over the sigmoid used for multi-label classification), so the station reports each class's **share of one window's probability**. Three consequences:

- **The scores of one window sum to 1.** A class holding 96% of a window leaves 4% for the other 14 794.
- **Two species singing at the same moment split the window**, so neither can reach 50%. A bar of 0.7, the station's usual, will pass a clear single-species window and miss overlapping ones; that is arithmetic, and it is why Perch wants a bar of its own (`MODEL_2_THRESHOLD`). The example above uses 0.35. That is a conservative choice and **not a validated one**; the measurement below says what it costs.
- **They are not comparable with another classifier's.** A 0.96 from Perch is a share of a window; a 0.96 from V2.4 is a sigmoid of a logit. The detection page puts them side by side because each is the classifier's own, not because they are on one scale.

### What a Perch bar costs: a measurement, and its limits

The real model (`perch-v2.onnx`, the same file the station runs) was run over 120 recordings, 8.4 hours and 6 069 five-second windows, from eight public soundscape data sets in which experts marked, window by window, which species were calling: Central Europe, Powdermill (Pennsylvania), Sapsucker Woods (New York), Sierra Nevada, Colombia and Costa Rica, Peru, Kenya and Hawai'i. A species counts as *found* when Perch's share for it reaches the bar in a window where the annotators marked it. Intervals are 95%, by resampling whole recordings.

| Bar | Annotated species found | Species reported that nobody marked, per window | Windows with no annotated bird that still report a species |
|---|---|---|---|
| 0.10 | 37% (35–40) | 0.25 | 30% (22–38) |
| 0.20 | 26% (24–28) | 0.10 | 8.5% (5.6–12.6) |
| 0.35 | 17% (15–20) | 0.04 | 3.3% (1.6–5.8) |
| 0.50 | 12% (10–15) | 0.02 | 1.5% (0.4–3.0) |

- **No bar tested found half of the annotated species and also reported fewer than one unmarked species in ten windows.** A lower bar finds more and reports more that was not marked; a higher one finds almost nothing once several species call.
- **More species, smaller shares.** At 0.35, 27% of the annotated species were found in windows with one marked species, 23% with two, 16% with three and 10% with five or more. A controlled mixture of 32 clean single-species segments (16 species) shows why: one species alone cleared 0.35 in 84% (72–97) of windows; two equally loud ones in 40% (25–56); three in 24%; four in 16%. A species 20 dB quieter than another received a median 6% of the louder one's share.
- **It does not transfer evenly.** At 0.35 the share found was 18% (16–20) in Central Europe, which supplies 74% of the marked species-window pairs, and 41% in Sapsucker Woods, but 5% in Colombia and Costa Rica, 3% in Peru, 8% in Kenya and 2% in Hawai'i, with three to five recordings in each of those. A station in the tropics or on an island should expect to find far fewer species than the table says.
- **Sound with no bird.** 155 clips of the ESC-50 environmental-sound set (rain, wind, thunderstorm, sea waves, engines, aircraft and trains) put a bird-species class at or above 0.35 in 1.3% (0.4–4.6) of windows. Any class at all, mostly the sound classes (Engine, Water and the like) that Perch also carries, reached 0.35 in 15.5% (10.6–22.0), and none of the 155 reached 0.70.
- **"Unmarked" is an upper bound on false reports.** The data sets' own descriptions say annotators leave out calls that are too faint or too brief, and some of the reports counted against Perch are right. Against each data set's own species list, as a best-case regional filter, 0.35 gave 0.02 unmarked species per window; a station with its coordinates set and the species filter on will sit between that and the table.

What this supports, and what it does not. A bar between **0.20 and 0.35** is where the unmarked-species rate falls to one in ten windows or better (0.10 at a bar of 0.20, 0.04 at 0.35); at 0.15 and below it is 0.14 per window or more, and at 0.50 three or four equally loud species are mostly lost (15% and 10% found in the mixtures). A bar above about 1/k cannot report k equally loud species at all. It does **not** show that any value is right for your station: 74% of the marked pairs come from one data set, four of the eight sets have only three recordings each, whether any of these recordings was in Perch's training data is unknown, and the study ran the model on its own, without the station's species filter or its ten-detections cap. A share is a class's portion of the window, not the probability that the species is there. Start at 0.35 if you would rather miss a bird than report one that is not there, lower it towards 0.20 if you would rather check extra reports, and judge by the detections your own station produces. The study's scripts, per-condition results and the source, licence and checksum of every recording are in `tools/perch-bar/`.

What this replaced: until this was found, Perch's raw outputs were put through V2.4's sigmoid like any other classifier's. Measured on one 30-second recording of a magpie, with the real model, **between 809 and 1 066 of its 14 795 classes cleared 0.70 in every one of its seven windows** (including windows of passing traffic and engine noise), so every window filled the station's ten-detections cap with confidences of 0.98 to 0.99: 70 detections of 42 "species" from a single bird. With the share, the same recording reports the magpie at about 96% in the four windows where it is clear and 11% in a marginal one (where a crow, *Corvus cornix*, holds 8.5%), and in the two windows of traffic and engine noise the largest share is 3.7% and 7.4%. That is one recording of one species, offered as the size of the effect and not as a validation. If you had raised `MODEL_2_THRESHOLD` to 0.98 or so to tame it, lower it: shares of that size almost never occur.

Sensitivity (`SENSITIVITY`) applies differently by output scale: on V2.4 (`sigmoid`, default `1.25`) it sets BirdNET-Pi's sigmoid slope `clamp(2 − S, 0.5, 1.5)`; on V3.0.1 (`probability`, default `1.0`) `1.0` leaves calibrated scores untouched while other values apply upstream BirdNET's logit-bias shift (`> 1.0` shifts scores up, `< 1.0` shifts them down); on Perch (`softmax`) it does nothing to Perch's shares. The start-up log says which each classifier uses (`output_scale=` on the `model loaded successfully` line): `sigmoid` for V2.4, `probability` for V3.0, `softmax` for Perch.

Perch's list also holds 200 classes that name a kind of sound and not a species (`Engine`, `Vehicle`, `Animal`, `Wild_animals`), taken from the FSD50K sound dataset. They are not removed: a window with no bird in it can have one of them as its largest share, and at a low bar it will be reported as a detection of that "species". If your bar is low enough to let them in, add the ones you see to the station's species exclusion list: **Species storage** (Admin → Species) lists every species the station has recorded and has an exclude action that adds to that list.

## Routing sources to classifiers

A second classifier runs only where a route sends it: every audio source is judged by the **primary alone** unless `MODEL_ROUTES` names it. That is deliberate — adding a classifier should not quietly double the inference cost of every microphone on a board that was keeping up. To send particular microphones to particular classifiers:

```ini
MODEL_ROUTES=pond:perch,garden:birdnet+perch
```

The source is its `audio_sources` row id — the same label `GET /api/v2/system/capture` lists, and the one each source's recordings carry in their file names, which is how the detection loop knows where a recording came from. A microphone set only in `birdnet.conf` records without an id in its file names, and is the source `local`: its detections are recorded under that name, and a route written for it reaches it. To run both classifiers on your only microphone:

```ini
MODEL_ROUTES=local:birdnet+perch
```

A microphone listed on the **Audio** page has an id of its own; name that id instead. Use `+` for more than one classifier on one source, and commas between sources.

Two rules here exist because a station runs unattended for months:

- **A source you do not name gets the primary classifier**, never nothing. Silence must not be reachable by forgetting to write a line.
- **A route naming a classifier you have not configured stops the station at startup**, where the journal and `--doctor` will show it. Accepting `pond:pecrh` and discovering at runtime that the pond routes to nothing would cost months of recordings from that microphone, and the station would look identical to one having a quiet season.

A classifier you configured but that is not running — the memory rule below declined it, its file is missing or will not load, or its labels file is missing or does not have one row per class the model scores — is not a typo, and it does not stop the others: the station starts without it, a route naming it falls back to the other classifiers the route names, or to the primary, and the journal (at WARN) and `birdnet_classifier_state` say which classifier and why. Only the primary classifier is one the detector cannot start without, and it too is refused when its labels file is not its model's length, rather than naming every species by another's row. A classifier that loads but that no route names judges nothing and still holds its memory; the start-up log and `--doctor` warn about it. `--doctor` loads every configured classifier and route the way the station will, in its *Classifiers* check, so a route typo or a second model that will not load fails there before a restart.

## What the station does with two opinions

Each classifier is judged against its own threshold, and the results are combined per chunk:

- **Union by species.** Anything any classifier reported above its threshold becomes a detection.
- **The highest confidence wins**, and the detection records **which** classifier gave it (`model_id`).
- **`model_agreement` counts how many distinct classifiers reported that species in that chunk.**

**Agreement is never folded into the confidence.** An averaged or bonused number would have no calibration behind it while sitting in the same column as a real one, quietly changing the meaning of every threshold you have set and every historical comparison you make. The confidence you see is the winning classifier's own output, unchanged.

`model_agreement` is `NULL` on rows written before this feature existed — a third state, and not the same as `1` ("one classifier asked, one answered").

**The range filter and the species lists apply to every classifier.** A species only a second classifier knows (most of Perch's frogs, insects and mammals, and birds BirdNET does not list) is looked up in the station's occurrence model by name, the same way the primary's are. Where the model scores it, it is admitted or held back as the primary's species are. Where the model has no score for it, it is held back while the filter is running, unless it is on the *Always allowed* list. With the V2.4 range filter that means every species V2.4 does not list, since that filter scores only V2.4's species. On a station with no location set nothing is held back for location, for any classifier. An *Allow* list binds on every classifier: one that names only Perch species leaves BirdNET nothing to record, and one that names only BirdNET species leaves Perch nothing. Only a list that matches no classifier's species at all is treated as a typo and ignored. Before this, a second classifier's species passed the species lists only, so Perch-only species were recorded wherever the station was. [Why isn't a bird heard here?](../guide/species.md#why-isnt-a-bird-heard-here) answers for every classifier's species the model scores.

> Both columns are stored on every detection, and read back in three places: a detection's own page, Station Health's **Models** section, and the API and exports (`model_id` and `model_agreement` on every detection row, and the CSV's last two columns).
>
> What each classifier *scored* is stored too, in `detection_model_scores`: one row per detection and classifier, in four states (heard it, scored it below its own bar, has no class for the species, or its window failed). The detection daemon writes it with the detection, in the same database call, but only for a chunk **two or more** classifiers listened to: with one, the detection row already is the whole record (its `Confidence` is that classifier's score, its `Cutoff` the bar), so a station running one classifier, and a source routed to one, store none and are shown no card. Rows exist for species that at least one classifier reported (a detection), and then for *every* classifier that listened, so "Perch scored this 41%, under its bar of 50%" is a number you can read even though Perch did not report the bird. A species no classifier reported has no rows: the scores are not a log of everything every classifier thought. A classifier that failed the chunk is recorded as failed, never answered from its previous window. Each detection's answers are keyed by its date, time, species **and clip**, so two sources that heard one bird in the same second keep their own. They are removed with their detection, and when a detection is relabelled: they were about the old species, and are not shown against the new one (the row keeps its own `model_id`, `model_agreement` and `Confidence`). The detection page shows them as **Who heard it**; `GET /api/v2/detections/models` returns them for one detection and `GET /api/v2/detections/export/model-scores` for a date range. Nothing averages them.
>
> ![The Who heard it card on a detection page, headed "Heard by 1 of 2 models that could judge it". birdnet-v3 heard it: 83%, cleared its bar of 70%. perch-v2 scored it 31%, under its bar of 50%. Each row has its own marker and bar line; nothing is averaged.](../images/detection-who-heard-it.png)
>
> **Two bars.** An answer is judged against *its classifier's* bar. The station then applies its own cutoff to the detection (a per-species setting, a dynamic threshold), kept on the row as `Cutoff`. They usually agree. When an answer met its own classifier's bar but not the station's, the card says so, so "heard it" is never read as "the station accepted it".
>
> Limits. A classifier reports at most its ten highest species per window, so in a very busy window it can have *heard* a species (its score at or above its bar, in the scores) without having been counted in `model_agreement`; the scores are the more exact of the two. And species are matched by scientific name as each classifier's labels write it: a name one model spells differently is a different species to the merge and to these rows alike. How much that matters can be counted from the label files the catalogue installs: 10,916 of V3.0's 11,560 scientific names (94.4%) also appear, spelled the same, in Perch's list, and 6,325 of V2.4's 6,522 (97.0%) in V3.0's. The other 644 of V3.0's names are not in Perch's list, and 469 of those are in a genus Perch does list, so some may be one species under two taxonomies' names (that was not checked name by name). For those species the card says "has no class for this species" about the classifier that knows it only by the other name, which is accurate about the label file and may not be about the bird. The detection page names a detection by its date, time and common name and shows the first match unless the link also names its clip; where two sources share all three it shows one of them, with that detection's own answers, review and comments.

## When a classifier fails a window

A window **fails** when its classifier returns an error or answers with NaN or infinite scores, which are never recorded. Ten failures in a row, with no answer since, make the classifier **Failing**: Station Health's Models card says so, `/station` shows a banner, and `birdnet_model_failing` is `1`. One answer ends it. A classifier that fails a window does not silence the others, and on a detection another classifier reported it is shown as *Did not answer: its window failed*. It is never shown as a score of 0%.

Two things follow that are easy to miss, both seen on the real models:

- **A failing classifier can cost the others their detections.** A human-voice score that is not finite is read as speech, because a damaged output must not switch the privacy filter off, and the filter then suppresses that chunk and the ones beside it whichever classifier heard the bird. On a recording where BirdNET+ V3.0 returned NaN for two windows, the pair of Perch classifiers that answered cleanly still lost three of the file's four detections; with `PRIVACY_RANK=0` (the filter off) all four were stored, the two failed windows recorded as failed beside Perch's answers. This is deliberate, and it is why *Failing* is shown rather than left to the logs.
- **Digital silence is not a failure.** BirdNET+ V3.0 preview 3 answers a window of exactly constant samples with NaN in all 11 560 outputs. So does a window with a single one-bit flip in zeros, and so does white noise below an RMS of about 6e-7; ten flipped bits are answered normally. Perch answers all of these. A muted, unplugged or null microphone delivers exact zeros, and a station that counted that as a failed window would have shown *"the classifier is failing every window"* after ten windows (about 45 seconds of audio) and said its model was damaged. The station now skips a window in which every sample is identical, tells neither classifier about it, and says so in the log (at most once every ten minutes: *part of this recording is digital silence*). The station's source-fault alert, which samples each source every five minutes, is what tells you the input is muted or unplugged; the change is that the classifiers no longer raise a second, wrong alarm about the same fault. Quiet but varying audio is still classified, so a very quiet noise floor can still fail on V3.0, and is then reported as failing, which is true of the model.

> Measured with V3.0 preview 3 (`BirdNET+_V3.0-preview3_Global_11K_FP32.onnx`) under onnxruntime 1.29.0 and, for the daemon behaviour, the station itself; the NaN threshold is a property of that file and may differ in a later release.

## Windows: what "the same chunk" means

Classifiers do not agree on how much audio a judgement covers. BirdNET+ V3.0.1 and BirdNET V2.4 both want 3.0 s (legacy V3.0-preview3 wanted 4.5 s); Perch v2 wants 5.0 s.

The station cuts each chunk to the **longest** window any loaded classifier wants, and advances by the **shortest**. Each classifier reads its own window from the start of the shared chunk.

The reason it is not simply "cut and step by the longest" is a gap you would never see. Cut at 5.0 s and step 5.0 s, and a 3.0 s BirdNET classifier hears the first 3.0 s of every chunk and never the last two seconds — audio no shorter-window classifier is ever given, recurring on every chunk for as long as the station runs, producing no error and no missing-data indicator. The detections that would have been there simply are not there.

Stepping by the shortest window removes it. The shortest-window classifier gets exactly the chunks it would have had running alone, and longer-window classifiers get overlapping chunks instead of gaps.

What this costs, so you can decide: a classifier whose window is longer than the shortest runs `longest ÷ shortest` more inferences — 5.0 ÷ 3.0 ≈ **1.67**, about 67 % more for Perch beside BirdNET+ V3.0.1 or V2.4 (or 5.0 ÷ 4.5 ≈ 1.11 beside legacy V3.0-preview3). The daemon logs it at startup as `extra_inference_ratio` alongside both window lengths, so you do not have to work it out:

```text
classifiers want different windows: chunking to the longest and stepping by the
shortest ... longest_window_secs=5.0 shortest_window_secs=3.0
extra_inference_ratio=1.6666666
```

One consequence worth knowing when you read detection times: a detection carries the **chunk's** span, not its own classifier's. A shorter-window classifier's detection can therefore show an end time later than the audio it actually read (up to 2 s later for a 3 s classifier paired with Perch's 5 s window). The recorded span always contains that audio, so a clip cut from it contains the detection. With one classifier the two are identical.

## Sample rates: Perch beside BirdNET V2.4

Classifiers need not want the same sample rate. Perch and BirdNET+ V3.0.1 both run at 32 kHz (so pairing them requires no second resample), while BirdNET V2.4 wants 48 kHz. Each recording is decoded once and resampled once per rate a classifier wants, from the decoded audio: the 32 kHz copy Perch reads beside V2.4 is, sample for sample, the copy it would read as the station's only classifier. Every classifier's window starts at the same instant, so the chunking above holds across rates: beside V2.4's 3 s, a chunk is 5 s long and advances 3 s.

What this costs: one more resample of every recording per extra rate, and a second copy of each chunk's audio while the recording is analysed. The daemon logs the rates at startup (`classifiers want different sample rates`). Neither cost has been measured on a Raspberry Pi. Station Health's **Models** section times each classifier's windows on your station, which shows whether the pair keeps up, but that time does not include the resampling.

Up to 0.19.0 the station refused to start with classifiers at two rates, which stopped all detection on a V2.4 station that added Perch as this page described.

## What the station refuses, and why

**More classifiers than the machine can hold.** All classifiers together may use at most **half** the machine's effective memory ceiling — the cgroup limit if there is one, otherwise physical memory — counting each model's file size plus a 256 MiB working-set allowance. On a 1 GB board that budget is 512 MiB, which one BirdNET model already fills, so a second is skipped and the arithmetic goes in the journal. A machine that will not report its memory gets one classifier, because "unknown" must not be read as "plenty".

**Nothing at all.** A station with no classifier is not a degraded station; it is a station that has stopped being what it is for. Startup refuses it.

## Not yet supported

**Bat classification.** `BattyBirdNET` is not a peer classifier — it is a chained second stage that consumes BirdNET **v2.4** embeddings and needs 256 kHz audio fed through *without* resampling. That needs a capture path, a deliberate no-resample route, BirdNET v2.4's 1024-wide *embedding* output (the `birdnet-v24` classifier here emits species scores, not embeddings), and the ultrasonic validation filter, none of which ship yet.

## See also

- [Settings & Detection](./settings.md) — thresholds, sensitivity and the rest of the detection knobs
- [Tuning Detection Accuracy](../guides/tuning.md) — what to change before reaching for a second model
- [Audio & Microphones](./audio.md) — the sources `MODEL_ROUTES` names
